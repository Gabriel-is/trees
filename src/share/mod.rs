//! Sharing on the home network: trees as a local Dropbox.
//!
//! While Tools → "Share on home network" is on, trees runs a small HTTP
//! server on this computer's home-network address and announces itself over
//! mDNS (`_trees._tcp`). Then:
//! - **Share links**: right-click a file → Copy share link gives an
//!   unguessable link to exactly that file (24 h by default) that anyone on
//!   the home network can open in a browser. Tools → Shared links lists them.
//! - **Send to**: other trees on the network are listed; the receiver
//!   accepts or declines, then pulls the file in ranges into its Downloads
//!   folder (resumable).
//! - **Phone**: a QR code opens a page where a phone uploads files into
//!   Downloads and downloads what's shared.
//!
//! Safety:
//! - Off until turned on; when off nothing listens and nothing is announced.
//! - Listens on the home-network address only, and answers only this
//!   computer and devices on that address's own subnet (not any private
//!   address: VPN and virtual-switch networks are refused). mDNS runs only on
//!   that interface too.
//! - Only on networks sharing was turned on in (`netid`); elsewhere it pauses.
//! - Every endpoint except a valid share link needs a signed-in phone (for
//!   what the phone page does), a paired trees (`pair`), or the home key;
//!   failed attempts are slowed down and an address that keeps failing is
//!   locked out.
//! - Phones sign in with a one-time code and get a token of their own
//!   (`phones`); the home key never goes to a phone.
//! - Requests must name this server's own address (`Host`), and nothing here
//!   follows a redirect.
//! - Links are 128-bit random tokens mapped to stored absolute paths: no part
//!   of a request is ever used as a path.
//! - Received and uploaded files only ever land in Downloads under a new
//!   name; nothing is overwritten. Windows is told they came from elsewhere
//!   (Mark of the Web), so it warns before running one.
//! - Offers between paired trees are encrypted; the files themselves go over
//!   plain HTTP on the home network for now (a follow-up).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub mod discover;
pub mod http;
pub mod links;
pub mod netid;
pub mod pages;
pub mod pair;
pub mod phones;
pub mod receive;
pub mod server;

pub use discover::Device;
pub use links::Link;
pub use pair::{PairView, Peer};
pub use phones::Phone;
pub use receive::{Offer, Transfer, TState};

/// The first port tried (the next free one up to +9 if it's taken).
pub const PORT: u16 = 47640;

/// Everything the server and the app share. One per process in the app;
/// tests make their own.
pub struct Hub {
    pub name: Mutex<String>,
    pub key: Mutex<String>,
    pub links: Mutex<links::LinkStore>,
    /// Where received and uploaded files go.
    pub downloads: PathBuf,
    /// Offers from other trees waiting for Accept / Decline.
    pub offers: Mutex<Vec<Offer>>,
    strikes: lockouts::Lockouts,
    /// Short messages for the app to show (an upload arrived...).
    pub notes: Mutex<Vec<String>>,
    pub repaint: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Requests are only answered while this is on.
    pub on: AtomicBool,
    /// Goes up every time sharing stops; downloads and uploads that started
    /// before then end.
    pub stops: Arc<AtomicU64>,
    /// This trees' id and the trees it has paired with.
    pub peers: Mutex<pair::Peers>,
    /// Phones signed in to the phone page, and the code that signs one in.
    pub phones: Mutex<phones::Phones>,
    /// A pairing waiting for its codes to be compared (one at a time).
    pub pairing: Mutex<Option<pair::Pairing>>,
    /// Other devices' pairing requests: waiting ones and how many lately.
    pub hellos: Mutex<pair::Hellos>,
    /// Proofs given to paired trees, each good for one offer.
    pub given: Mutex<Vec<pair::Given>>,
    /// When the person was last told that an older trees tried to send.
    old_sender: Mutex<Option<Instant>>,
    /// Bytes promised to uploads and receives still being written, so
    /// several at once can't together fill the Downloads drive.
    pub reserved: Mutex<u64>,
    /// Tests: pretend the Downloads drive has this much free.
    #[cfg(test)]
    pub fake_free: Mutex<Option<u64>>,
}

/// Space held for one upload or receive; shrinks as it's written and is
/// given back when dropped.
pub struct Reservation<'a> {
    hub: &'a Hub,
    left: u64,
}

impl Reservation<'_> {
    pub fn wrote(&mut self, n: u64) {
        let d = n.min(self.left);
        if d > 0 {
            self.left -= d;
            if let Ok(mut r) = self.hub.reserved.lock() {
                *r = r.saturating_sub(d);
            }
        }
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let left = std::mem::take(&mut self.left);
        if let Ok(mut r) = self.hub.reserved.lock() {
            *r = r.saturating_sub(left);
        }
    }
}

impl Hub {
    /// Who is locked out.
    pub fn guard(&self) -> std::sync::MutexGuard<'_, Guard> {
        self.strikes.get()
    }

    #[cfg(test)]
    fn panic_in_guard(&self) {
        std::thread::scope(|s| {
            let held = s.spawn(|| {
                let _held = self.guard();
                panic!("on purpose");
            });
            held.join().unwrap_err();
        });
    }

    pub fn new(links: links::LinkStore, downloads: PathBuf, key: &str, name: &str) -> Hub {
        Hub {
            name: Mutex::new(name.to_string()),
            key: Mutex::new(key.to_string()),
            links: Mutex::new(links),
            downloads,
            offers: Mutex::new(Vec::new()),
            strikes: Default::default(),
            notes: Mutex::new(Vec::new()),
            repaint: Mutex::new(None),
            on: AtomicBool::new(true),
            stops: Arc::default(),
            peers: Mutex::new(pair::Peers::in_memory()),
            phones: Mutex::new(phones::Phones::default()),
            pairing: Mutex::new(None),
            hellos: Mutex::default(),
            given: Mutex::default(),
            old_sender: Mutex::new(None),
            reserved: Mutex::new(0),
            #[cfg(test)]
            fake_free: Mutex::new(None),
        }
    }

    /// Free space on the Downloads drive, if it can be told (not for a
    /// folder on another computer).
    pub fn free(&self) -> Option<u64> {
        #[cfg(test)]
        if let Some(f) = self.fake_free.lock().ok().and_then(|f| *f) {
            return Some(f);
        }
        free_space(&self.downloads)
    }

    /// Holds `len` bytes on the Downloads drive if they fit next to what's
    /// already held (leaving `UPLOAD_RESERVE` free).
    pub fn reserve(&self, len: u64) -> Option<Reservation<'_>> {
        let mut r = self.reserved.lock().ok()?;
        let all = len.checked_add(*r)?;
        // Unknown: try it. A full drive then fails the write.
        if self.free().is_some_and(|free| !upload_fits(all, free)) {
            return None;
        }
        *r += len;
        Some(Reservation { hub: self, left: len })
    }

    pub fn key(&self) -> String {
        self.key.lock().map(|k| k.clone()).unwrap_or_default()
    }

    pub fn name(&self) -> String {
        self.name.lock().map(|k| k.clone()).unwrap_or_default()
    }

    /// Sharing stops: nothing is answered, and what is running ends.
    pub fn halt(&self) {
        self.on.store(false, Ordering::SeqCst);
        self.stops.fetch_add(1, Ordering::SeqCst);
    }

    /// An older trees tried to send here. Anyone could have asked, so the
    /// note says nothing they chose and comes at most once per `WINDOW`.
    pub fn note_old_sender(&self, now: Instant) {
        let Ok(mut last) = self.old_sender.lock() else { return };
        if last.is_none_or(|t| now.duration_since(t) >= WINDOW) {
            *last = Some(now);
            drop(last);
            self.note("A computer with an older trees tried to send a file here. Update trees on that computer, then send again".into());
        }
    }

    pub fn note(&self, text: String) {
        if let Ok(mut n) = self.notes.lock() {
            n.push(text);
        }
        self.repaint();
    }

    pub fn repaint(&self) {
        if let Some(r) = self.repaint.lock().ok().and_then(|r| r.clone()) {
            r();
        }
    }
}

// ---------------------------------------------------------------- rate limit

/// Apart from the rest, so that nothing else in here, `server` and `pair`
/// included, can lock the list its own way: the compiler refuses.
mod lockouts {
    use std::sync::{Mutex, MutexGuard};

    #[derive(Default)]
    pub struct Lockouts(Mutex<super::Guard>);

    impl Lockouts {
        /// Asked and counted in even if a thread panicked while it held this:
        /// skipping the question would let everyone in, and what it holds
        /// makes sense after any single step.
        pub fn get(&self) -> MutexGuard<'_, super::Guard> {
            self.0.lock().unwrap_or_else(|e| e.into_inner())
        }
    }
}

/// Failed key or token attempts per address: after `MAX_FAILS` within
/// `WINDOW` the address is locked out for `LOCKOUT`.
#[derive(Default)]
pub struct Guard {
    /// Wrong keys and failed pairing proofs: past `MAX_FAILS` the address is
    /// locked out of everything.
    seen: HashMap<IpAddr, Strikes>,
    /// Share links that don't exist (expired, revoked, mistyped): counted
    /// apart and more leniently, and they lock only the links, so a phone
    /// retrying a dead link can still use valid ones and the key routes.
    link_misses: HashMap<IpAddr, Strikes>,
    /// Addresses whose pairing request was cancelled here: no new pairing
    /// prompts from them for a while (no popping up the dialog again and again).
    pair_quiet: HashMap<IpAddr, Instant>,
}

/// How long a cancelled pairing keeps that address from asking again.
pub const PAIR_QUIET: Duration = Duration::from_secs(600);

struct Strikes {
    fails: u32,
    first: Instant,
    locked_until: Option<Instant>,
}

pub const MAX_FAILS: u32 = 8;
/// Dead-link opens per address before links are locked for it. Tokens are
/// 128-bit, so this only needs to stop a scan, not a few honest retries.
pub const MAX_LINK_MISSES: u32 = 40;
pub const WINDOW: Duration = Duration::from_secs(600);
pub const LOCKOUT: Duration = Duration::from_secs(600);
/// Most addresses tracked per table; the oldest go first past this.
pub const GUARD_CAP: usize = 1024;

/// The address strikes are kept under: IPv6 by its /64 (one device can
/// pick any address in its /64), IPv4 as it is.
pub fn strike_key(ip: IpAddr) -> IpAddr {
    match unmap(ip) {
        IpAddr::V6(v6) => IpAddr::V6(std::net::Ipv6Addr::from(u128::from(v6) & !((1u128 << 64) - 1))),
        v4 => v4,
    }
}

fn strike(map: &mut HashMap<IpAddr, Strikes>, ip: IpAddr, now: Instant, max: u32) {
    let ip = strike_key(ip);
    if map.len() >= GUARD_CAP && !map.contains_key(&ip) {
        map.retain(|_, s| now.duration_since(s.first) < WINDOW || s.locked_until.is_some_and(|t| now < t));
        // Still full (many addresses inside the window): drop the oldest
        // unlocked ones, so the table stays bounded.
        while map.len() >= GUARD_CAP {
            let oldest = map.iter().filter(|(_, s)| s.locked_until.is_none()).min_by_key(|(_, s)| s.first).map(|(k, _)| *k);
            let Some(k) = oldest.or_else(|| map.iter().min_by_key(|(_, s)| s.first).map(|(k, _)| *k)) else { break };
            map.remove(&k);
        }
    }
    let s = map.entry(ip).or_insert(Strikes { fails: 0, first: now, locked_until: None });
    if now.duration_since(s.first) >= WINDOW && s.locked_until.map_or(true, |t| now >= t) {
        *s = Strikes { fails: 0, first: now, locked_until: None };
    }
    s.fails += 1;
    if s.fails >= max {
        s.locked_until = Some(now + LOCKOUT);
    }
}

fn locked(map: &HashMap<IpAddr, Strikes>, ip: IpAddr, now: Instant) -> bool {
    map.get(&strike_key(ip)).and_then(|s| s.locked_until).is_some_and(|t| now < t)
}

impl Guard {
    pub fn pair_declined(&mut self, ip: IpAddr, now: Instant) {
        self.pair_quiet.retain(|_, t| now < *t);
        self.pair_quiet.insert(strike_key(ip), now + PAIR_QUIET);
    }

    pub fn pair_quiet(&self, ip: IpAddr, now: Instant) -> bool {
        self.pair_quiet.get(&strike_key(ip)).is_some_and(|t| now < *t)
    }

    /// Locked out of everything (too many wrong keys).
    pub fn blocked(&self, ip: IpAddr, now: Instant) -> bool {
        locked(&self.seen, ip, now)
    }

    pub fn fail(&mut self, ip: IpAddr, now: Instant) {
        strike(&mut self.seen, ip, now, MAX_FAILS);
    }

    /// Locked out of share links only (too many links that don't exist).
    pub fn links_blocked(&self, ip: IpAddr, now: Instant) -> bool {
        locked(&self.link_misses, ip, now)
    }

    pub fn link_miss(&mut self, ip: IpAddr, now: Instant) {
        strike(&mut self.link_misses, ip, now, MAX_LINK_MISSES);
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.seen.len() + self.link_misses.len()
    }
}

// ---------------------------------------------------------------- network helpers

/// This computer's address on the home network (the one the router gave
/// it), found by asking the OS which way it would go out; nothing is sent.
pub fn lan_ip() -> Option<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.168.0.1:9").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified() && is_lan(ip)).then_some(ip)
}

/// A home-network address: private or link-local (IPv4), unique-local or
/// link-local (IPv6).
pub fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.is_private() || v4.is_link_local() || v4.is_loopback();
            }
            (v6.segments()[0] & 0xfe00) == 0xfc00 || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// One of this computer's own networks: an interface address and its prefix
/// length (`192.168.0.210/24`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subnet {
    pub addr: IpAddr,
    pub prefix: u8,
}

impl Subnet {
    pub fn new(addr: IpAddr, prefix: u8) -> Subnet {
        Subnet { addr: unmap(addr), prefix }
    }

    /// `ip` is on this network (same address family, same leading bits).
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, unmap(ip)) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                let p = self.prefix.min(32) as u32;
                let mask = if p == 0 { 0 } else { u32::MAX << (32 - p) };
                u32::from(a) & mask == u32::from(b) & mask
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                let p = self.prefix.min(128) as u32;
                let mask = if p == 0 { 0 } else { u128::MAX << (128 - p) };
                u128::from(a) & mask == u128::from(b) & mask
            }
            _ => false,
        }
    }
}

/// `::ffff:a.b.c.d` as plain IPv4.
fn unmap(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

/// This computer's home-network subnets: every interface address that is
/// private or link-local, with its real prefix. Read from the OS at most
/// every few seconds (the server asks on every request).
pub fn local_subnets() -> Vec<Subnet> {
    static CACHE: Mutex<Option<(Instant, Vec<Subnet>)>> = Mutex::new(None);
    let Ok(mut c) = CACHE.lock() else { return read_subnets() };
    if let Some((at, v)) = c.as_ref() {
        if at.elapsed() < Duration::from_secs(5) {
            return v.clone();
        }
    }
    let v = read_subnets();
    *c = Some((Instant::now(), v.clone()));
    v
}

fn read_subnets() -> Vec<Subnet> {
    let Ok(ifs) = if_addrs::get_if_addrs() else { return Vec::new() };
    ifs.iter()
        .filter_map(|i| match &i.addr {
            if_addrs::IfAddr::V4(a) => Some(Subnet::new(IpAddr::V4(a.ip), a.prefixlen)),
            if_addrs::IfAddr::V6(a) => Some(Subnet::new(IpAddr::V6(a.ip), a.prefixlen)),
        })
        .filter(|s| !s.addr.is_loopback() && is_lan(s.addr))
        .collect()
}

/// The subnet(s) of the interface that holds `local` (the address the server
/// is bound to): the one network sharing is for.
pub fn subnets_of(local: IpAddr, all: &[Subnet]) -> Vec<Subnet> {
    let local = unmap(local);
    all.iter().copied().filter(|s| s.addr == local).collect()
}

/// Who may talk to a server listening on `local`: this computer, and
/// devices on the same subnet as `local` on one of `subnets` (this
/// computer's networks). Any other private address (a VPN's network, a
/// Hyper-V/WSL switch, a network routed beyond the router) is refused, even
/// though it is "private".
pub fn peer_ok_on(peer: IpAddr, local: IpAddr, subnets: &[Subnet]) -> bool {
    let peer = unmap(peer);
    if peer.is_loopback() {
        return true;
    }
    is_lan(peer) && subnets_of(local, subnets).iter().any(|s| s.contains(peer))
}

/// Who may talk to the server at all: this computer, and devices on one of
/// this computer's own home-network subnets.
pub fn peer_ok(ip: IpAddr) -> bool {
    let ip = unmap(ip);
    ip.is_loopback() || (is_lan(ip) && local_subnets().iter().any(|s| s.contains(ip)))
}

/// A new home key: 10 letters and digits that can't be mixed up (~50 bits).
pub fn new_key() -> String {
    const ABC: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut raw = [0u8; 10];
    getrandom::getrandom(&mut raw).expect("the OS random number generator");
    let k: String = raw.iter().map(|b| ABC[*b as usize % ABC.len()] as char).collect();
    // One in many thousands looks like a pattern (AAAAAB...): draw again.
    if key_problem(&k).is_some() { new_key() } else { k }
}

pub const MIN_KEY: usize = 10;

/// Why `key` won't do as a home key (typed in by a person); None = it's fine.
/// Every key made by `new_key` passes.
pub fn key_problem(key: &str) -> Option<&'static str> {
    const WORDS: &[&str] = &["PASSWORD", "PASSWORT", "PASSW0RD", "QWERTY", "QWERTZ", "AZERTY", "ASDFG", "ZXCVB", "1Q2W3E", "LETMEIN", "WELCOME", "ILOVEYOU", "HOMEKEY", "CHANGEME"];
    let k = key.to_ascii_uppercase();
    let b = k.as_bytes();
    if b.len() < MIN_KEY {
        return Some("a home key needs at least 10 letters and digits");
    }
    if b.len() > 64 || !b.iter().all(u8::is_ascii_alphanumeric) {
        return Some("a home key is only letters and digits, 64 at most");
    }
    let kinds = b.iter().collect::<std::collections::HashSet<_>>().len();
    // Neighbours that repeat or count up or down (AAAA, 1234, FEDC).
    let steps = b.windows(2).filter(|w| w[0].abs_diff(w[1]) <= 1).count();
    // Only digits is a phone number or a date.
    if kinds < 5 || steps * 2 > b.len() - 1 || b.iter().all(u8::is_ascii_digit) || WORDS.iter().any(|w| k.contains(w)) {
        return Some("that home key is too easy to guess");
    }
    None
}

/// Constant-time string compare (keys).
pub fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// This computer's name ("Desk-PC"), the default device name.
pub fn computer_name() -> String {
    let env = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_default();
    if env.trim().is_empty() { "trees".into() } else { env.trim().to_string() }
}

pub fn device_name(s: &crate::settings::Settings) -> String {
    let n = s.share_name.trim();
    if n.is_empty() { computer_name() } else { n.chars().take(40).collect() }
}

/// Where received files go (TREES_DOWNLOADS_DIR overrides, for tests).
pub fn downloads_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("TREES_DOWNLOADS_DIR") {
        return PathBuf::from(d);
    }
    dirs::download_dir().or_else(|| dirs::home_dir().map(|h| h.join("Downloads"))).unwrap_or_else(std::env::temp_dir)
}

/// A file name from another device made safe to use in Downloads: no
/// folders, no `..`, no characters Windows refuses, not empty.
pub fn safe_name(raw: &str) -> String {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = last.chars().filter(|c| !hidden_char(*c) && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')).collect();
    s = s.trim().trim_end_matches(['.', ' ']).to_string();
    if s.chars().all(|c| c == '.') {
        s.clear();
    }
    // Reserved device names (CON, NUL, COM1, CONIN$...) can't be files on
    // Windows; older Windows 10 also reserves COM¹-COM³ and LPT¹-LPT³.
    let stem: String = s.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let numbered = |p: &str| stem.strip_prefix(p).is_some_and(|n| matches!(n, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"));
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") || numbered("COM") || numbered("LPT") {
        s = format!("_{s}");
    }
    let s = shorten_keeping_ext(&s, MAX_NAME_CHARS);
    if s.is_empty() { "file".into() } else { s }
}

/// Longest name kept from another device, as Windows counts (UTF-16 units: an
/// emoji is two). It takes 255, and trees adds an ending while receiving.
pub const MAX_NAME_CHARS: usize = 180;

fn units(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The start of `s`, at most `max` UTF-16 units, no character cut in two.
fn first_units(s: &str, max: usize) -> &str {
    let mut n = 0;
    let end = s.char_indices().find(|(_, c)| {
        n += c.len_utf16();
        n > max
    });
    &s[..end.map_or(s.len(), |(i, _)| i)]
}

/// `name` cut to `max` UTF-16 units, keeping a short extension (`.mp4`) so
/// Windows still knows what the file is.
pub fn shorten_keeping_ext(name: &str, max: usize) -> String {
    if units(name) <= max {
        return name.to_string();
    }
    let ext = name.rsplit_once('.').filter(|(stem, ext)| !stem.is_empty() && (1..=16).contains(&ext.chars().count()) && !ext.contains(' '));
    match ext {
        Some((stem, ext)) if units(ext) + 2 <= max => {
            let stem = first_units(stem, max - units(ext) - 1).trim_end_matches(['.', ' ']);
            if stem.is_empty() { ext.to_string() } else { format!("{stem}.{ext}") }
        }
        _ => first_units(name, max).trim_end_matches(['.', ' ']).to_string(),
    }
}

/// A name or label from another device made safe to show: no control,
/// bidi or invisible characters (they can make `\u{202E}gpj.exe` read as
/// `exe.jpg`), trimmed, at most `max` characters.
pub fn clean_label(raw: &str, max: usize) -> String {
    raw.chars().filter(|c| !hidden_char(*c)).collect::<String>().trim().chars().take(max).collect()
}

/// Characters that never belong in a file name or a label from another
/// device: control characters, text-direction overrides, and invisible ones.
pub fn hidden_char(c: char) -> bool {
    c.is_control() || is_bidi_control(c) || matches!(c, '\u{200B}' | '\u{2060}'..='\u{2064}' | '\u{FEFF}' | '\u{180E}' | '\u{00AD}' | '\u{034F}' | '\u{FFF9}'..='\u{FFFB}')
}

/// Characters that reorder text (RIGHT-TO-LEFT OVERRIDE and friends): a name
/// with them can show `exe.txt` for a file that is really `.exe`.
pub fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}')
}

/// Phone uploads stream into `.<12 hex>.trees-upload` in Downloads first.
pub const UPLOAD_PART_EXT: &str = ".trees-upload";

/// One of our own upload part files (by its exact name shape).
pub fn is_upload_part(name: &str) -> bool {
    name.strip_prefix('.').and_then(|n| n.strip_suffix(UPLOAD_PART_EXT)).is_some_and(|h| h.len() == 12 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
}

/// Removes upload part files left in `dir` by a trees that was closed (or
/// crashed) mid-upload. Only our own exact name shape, and only ones nothing
/// has written to for an hour (a live upload writes every few seconds).
pub fn sweep_upload_parts(dir: &Path, older_than: Duration) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !is_upload_part(&name) {
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        let stale = md.is_file() && md.modified().ok().and_then(|m| m.elapsed().ok()).is_some_and(|age| age >= older_than);
        if stale && std::fs::remove_file(e.path()).is_ok() {
            n += 1;
        }
    }
    n
}

/// Claims a new name for `name` in `dir` (creating an empty file there so
/// nobody else takes it) and returns it. Never an existing file.
pub fn reserve_unique(dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    for _ in 0..1000 {
        let p = crate::entries::unique_name(dir, name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(_) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("no free name"))
}

/// Marks a file as coming from another device (Windows' Mark of the Web), so
/// Windows warns before running it and Office opens it read-only. Drives that
/// can't hold the mark (exFAT) go without.
fn mark_from_elsewhere(file: &Path) {
    #[cfg(windows)]
    {
        let mut stream = file.as_os_str().to_os_string();
        stream.push(":Zone.Identifier");
        let _ = std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
    }
    #[cfg(not(windows))]
    let _ = file;
}

/// Moves a finished `.part` file to a new name in `dir`, never over an
/// existing file. It's marked as coming from elsewhere before it gets its name.
pub fn finish_part(part: &Path, dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    mark_from_elsewhere(part);
    let target = reserve_unique(dir, name)?;
    // The reserved empty file is ours; the rename replaces only it.
    if let Err(e) = std::fs::rename(part, &target) {
        let _ = std::fs::remove_file(&target);
        return Err(e);
    }
    Ok(target)
}

/// Free space on the drive holding `dir`.
pub fn free_space(dir: &Path) -> Option<u64> {
    crate::space::scan::volume_of(dir).map(|v| v.1)
}

/// Space kept free on the Downloads drive when a phone uploads.
pub const UPLOAD_RESERVE: u64 = 512 * 1024 * 1024;

/// An upload of `len` bytes fits while leaving `UPLOAD_RESERVE` free.
pub fn upload_fits(len: u64, free: u64) -> bool {
    len.checked_add(UPLOAD_RESERVE).is_some_and(|need| need <= free)
}

// ---------------------------------------------------------------- the app's hub

struct Running {
    server: Arc<server::Server>,
    addr: SocketAddr,
    name: String,
    checked: Instant,
}

/// Counts starts and stops, so a watcher of an earlier run knows it's over.
static RUN: AtomicU64 = AtomicU64::new(0);
/// The network sharing is paused on (not one it was turned on in).
static PAUSED: Mutex<Option<String>> = Mutex::new(None);
/// When the person last turned sharing on: the network then is one to share on.
static ENABLED_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// Turning sharing on without a network counts for one that comes up this soon.
const ENABLE_WINDOW: Duration = Duration::from_secs(120);

fn just_enabled(at: Option<Instant>, now: Instant) -> bool {
    at.is_some_and(|t| now.duration_since(t) < ENABLE_WINDOW)
}

struct NetCheck {
    ip: IpAddr,
    at: Instant,
    /// None = still being worked out.
    result: Option<Result<String, String>>,
}
static NET: Mutex<Option<NetCheck>> = Mutex::new(None);

/// The id of the network `ip` is on, worked out in the background: None
/// until it's known (`tick` is called again then).
fn network_of(ip: IpAddr, ctx: &eframe::egui::Context) -> Option<Result<String, String>> {
    let mut net = NET.lock().ok()?;
    if let Some(c) = net.as_ref().filter(|c| c.ip == ip) {
        match &c.result {
            None if c.at.elapsed() < Duration::from_secs(30) => return None,
            Some(r) if c.at.elapsed() < Duration::from_secs(10) => return Some(r.clone()),
            _ => {}
        }
    }
    let at = Instant::now();
    *net = Some(NetCheck { ip, at, result: None });
    drop(net);
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let r = netid::identify(ip);
        if let Ok(mut net) = NET.lock() {
            if let Some(c) = net.as_mut().filter(|c| c.ip == ip && c.at == at) {
                *c = NetCheck { ip, at: Instant::now(), result: Some(r) };
            }
        }
        *TRIED_AT.lock().unwrap() = None;
        ctx.request_repaint();
    });
    None
}

/// While the server runs: stop answering as soon as this computer is on
/// another network. Its own thread, because a minimized window doesn't tick.
fn watch_network(hub: Arc<Hub>, run: u64, ip: IpAddr, id: String) {
    std::thread::spawn(move || {
        let mut unsure = 0;
        while RUN.load(Ordering::SeqCst) == run {
            std::thread::sleep(Duration::from_secs(4));
            let moved = lan_ip() != Some(ip)
                || match netid::identify(ip) {
                    Ok(now) => {
                        unsure = 0;
                        now != id
                    }
                    // A router can be slow once; not three times running.
                    Err(_) => {
                        unsure += 1;
                        unsure >= 3
                    }
                };
            if moved {
                let Ok(_running) = RUNNING.lock() else { return };
                if RUN.load(Ordering::SeqCst) == run {
                    // `tick` sees this, stops the server and looks again.
                    hub.halt();
                    stop_transfers(&transfers(), MOVED);
                    hub.repaint();
                }
                return;
            }
        }
    });
}

/// The person turned sharing on here: this network is one to share on.
pub fn enabled_here() {
    *ENABLED_AT.lock().unwrap() = Some(Instant::now());
    *TRIED_AT.lock().unwrap() = None;
    *PROBLEM.lock().unwrap() = None;
}

/// Sharing is on but paused, because this network isn't one it was turned on
/// in (its id).
pub fn paused_on() -> Option<String> {
    PAUSED.lock().ok()?.clone()
}

static HUB: OnceLock<Arc<Hub>> = OnceLock::new();
static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
/// Why sharing couldn't start (shown in the Tools menu and windows).
static PROBLEM: Mutex<Option<String>> = Mutex::new(None);
static TRANSFERS: Mutex<Vec<Arc<Transfer>>> = Mutex::new(Vec::new());
static TRIED_AT: Mutex<Option<Instant>> = Mutex::new(None);

pub fn hub() -> Arc<Hub> {
    HUB.get_or_init(|| {
        let cfg = crate::settings::config_dir();
        let hub = Arc::new(Hub::new(links::LinkStore::load(cfg.join("share_links.json")), downloads_dir(), "", &computer_name()));
        if let Ok(mut p) = hub.peers.lock() {
            *p = pair::Peers::load(cfg.join("share_peers.json"));
        }
        if let Ok(mut p) = hub.phones.lock() {
            *p = phones::Phones::load(cfg.join("share_phones.json"));
        }
        // Downloads that were stopped (or cut off by closing trees) come back paused.
        if let Ok(mut t) = TRANSFERS.lock() {
            for o in receive::load_unfinished(&cfg) {
                if same_part(&t, &receive::part_path(&hub.downloads, &o)).is_none() {
                    t.push(Transfer::paused(o, &hub.downloads, "Paused when trees closed"));
                }
            }
        }
        hub
    })
    .clone()
}

/// Keeps the server matching the settings: started, renamed, moved to a new
/// address, or stopped. Cheap; called every frame. Returns a network to
/// remember as one to share on (`Settings::share_networks`).
#[must_use]
pub fn tick(s: &crate::settings::Settings, ctx: &eframe::egui::Context) -> Option<String> {
    let hub = hub();
    if let Ok(mut r) = hub.repaint.lock() {
        if r.is_none() {
            let c = ctx.clone();
            *r = Some(Arc::new(move || c.request_repaint()));
        }
    }
    if let Ok(mut k) = hub.key.lock() {
        if *k != s.share_key {
            // A new home key signs every phone out.
            if !k.is_empty() {
                if let Ok(mut p) = hub.phones.lock() {
                    p.clear();
                }
            }
            *k = s.share_key.clone();
        }
    }
    let name = device_name(s);
    if let Ok(mut n) = hub.name.lock() {
        if *n != name {
            *n = name.clone();
        }
    }
    let want = s.share_on && !s.share_key.is_empty();
    let mut adopt = None;
    let Ok(mut run) = RUNNING.lock() else { return None };
    match (run.is_some(), want) {
        (false, true) => {
            // Not on a network: try again every few seconds, not every frame.
            let mut tried = TRIED_AT.lock().unwrap();
            if tried.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
                return None;
            }
            *tried = Some(Instant::now());
            drop(tried);
            ctx.request_repaint_after(Duration::from_secs(15));
            let set_problem = |e: String, paused: Option<String>| {
                *PROBLEM.lock().unwrap() = Some(e);
                std::mem::replace(&mut *PAUSED.lock().unwrap(), paused)
            };
            let Some(ip) = lan_ip() else {
                set_problem("this computer isn't on a home network".into(), None);
                return None;
            };
            let id = match network_of(ip, ctx)? {
                Ok(id) => id,
                Err(e) => {
                    set_problem(e, None);
                    return None;
                }
            };
            let just_enabled = just_enabled(*ENABLED_AT.lock().unwrap(), Instant::now());
            match netid::decide(&id, &s.share_networks, s.share_networks_set, just_enabled) {
                netid::Decision::Known => {}
                netid::Decision::Adopt => adopt = Some(id.clone()),
                netid::Decision::Paused => {
                    let before = set_problem("sharing is paused here: this isn't a network you turned it on in".into(), Some(id.clone()));
                    if before.as_ref() != Some(&id) {
                        hub.note("Sharing is paused: this is a different network. Tools → Share on this network too turns it on here".into());
                    }
                    return None;
                }
            }
            match start(hub.clone(), ip).map_err(|e| e.to_string()) {
                Ok((server, addr)) => {
                    hub.on.store(true, Ordering::SeqCst);
                    *ENABLED_AT.lock().unwrap() = None;
                    *PAUSED.lock().unwrap() = None;
                    let n = RUN.fetch_add(1, Ordering::SeqCst) + 1;
                    watch_network(hub.clone(), n, ip, id);
                    discover::start();
                    discover::announce(&name, addr.port(), &hub.peers.lock().map(|p| p.me()).unwrap_or_default());
                    // Parts of uploads cut off when trees last closed.
                    let dl = hub.downloads.clone();
                    std::thread::spawn(move || sweep_upload_parts(&dl, Duration::from_secs(3600)));
                    *run = Some(Running { server, addr, name, checked: Instant::now() });
                    *PROBLEM.lock().unwrap() = None;
                }
                Err(e) => *PROBLEM.lock().unwrap() = Some(e),
            }
        }
        (true, true) => {
            let r = run.as_mut().unwrap();
            if r.name != name {
                discover::announce(&name, r.addr.port(), &hub.peers.lock().map(|p| p.me()).unwrap_or_default());
                r.name = name;
            }
            // The router may hand out a new address: follow it. Or this is
            // another network now (`watch_network` turned answering off).
            let look = r.checked.elapsed() > Duration::from_secs(5);
            if look {
                r.checked = Instant::now();
            }
            if !hub.on.load(Ordering::SeqCst) || (look && lan_ip() != Some(r.addr.ip())) {
                stop_transfers(&transfers(), MOVED);
                stop_running(&mut run, &hub);
                *NET.lock().unwrap() = None;
                *TRIED_AT.lock().unwrap() = None;
                ctx.request_repaint();
            }
        }
        (true, false) => stop_running(&mut run, &hub),
        (false, false) => {
            *PAUSED.lock().unwrap() = None;
            *PROBLEM.lock().unwrap() = None;
        }
    }
    adopt
}

/// Why transfers paused when the network changed under them.
const MOVED: &str = "the network changed";

/// Pauses what is being received; Resume carries on from the part file.
fn stop_transfers(list: &[Arc<Transfer>], why: &str) {
    for t in list.iter().filter(|t| t.is_running()) {
        t.stop(why);
    }
}

fn stop_running(run: &mut Option<Running>, hub: &Hub) {
    hub.halt();
    RUN.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut p) = hub.phones.lock() {
        p.drop_codes();
    }
    if let Some(r) = run.take() {
        r.server.unblock();
    }
    discover::stop();
    if let Ok(mut o) = hub.offers.lock() {
        o.clear();
    }
    // A code from this network isn't one to say Pair to on the next.
    if let Ok(mut p) = hub.pairing.lock() {
        *p = None;
    }
    if let Ok(mut g) = hub.given.lock() {
        g.clear();
    }
}

/// On exit: stop announcing, and remember unfinished downloads.
pub fn shutdown() {
    if let Ok(mut run) = RUNNING.lock() {
        if let Some(h) = HUB.get() {
            stop_running(&mut run, h);
        }
    }
    save_unfinished();
}

/// Starts the server on `ip` (the first free port from `PORT`).
pub fn start(hub: Arc<Hub>, ip: IpAddr) -> anyhow::Result<(Arc<server::Server>, SocketAddr)> {
    let mut last = None;
    for port in PORT..PORT + 10 {
        match server::serve(hub.clone(), SocketAddr::new(ip, port)) {
            Ok(x) => return Ok(x),
            Err(e) => last = Some(e),
        }
    }
    Err(anyhow::anyhow!("no free port: {}", last.map(|e| e.to_string()).unwrap_or_default()))
}

/// `http://ip:port` while sharing is on.
pub fn base_url() -> Option<String> {
    let run = RUNNING.lock().ok()?;
    let r = run.as_ref()?;
    Some(format!("http://{}", r.addr))
}

pub fn is_running() -> bool {
    RUNNING.lock().is_ok_and(|r| r.is_some())
}

pub fn problem() -> Option<String> {
    PROBLEM.lock().ok()?.clone()
}

pub fn link_url(base: &str, token: &str) -> String {
    format!("{base}/s/{token}")
}

/// What the QR code holds: the phone page with a code that signs one phone
/// in, once, within a few minutes. Changes when it's used or runs out.
pub fn phone_url() -> Option<String> {
    let base = base_url()?;
    let code = hub().phones.lock().ok()?.code(Instant::now());
    Some(format!("{base}/phone?code={code}"))
}

/// Signed-in phones, last used first.
pub fn signed_in_phones() -> Vec<Phone> {
    hub().phones.lock().map(|p| p.live(links::now_secs())).unwrap_or_default()
}

pub fn forget_phone(id: &str) {
    if let Ok(mut p) = hub().phones.lock() {
        p.forget(id);
    }
}

/// Signs every phone out; the QR code changes too.
pub fn forget_all_phones() {
    if let Ok(mut p) = hub().phones.lock() {
        p.clear();
    }
}

/// A share link for one file (sharing must be on for it to open).
pub fn create_link(path: &Path, sent_to: Option<String>) -> Result<Link, String> {
    let hub = hub();
    let mut l = hub.links.lock().map_err(|_| "busy".to_string())?;
    l.create(path, links::now_secs(), sent_to)
}

pub fn live_links() -> Vec<Link> {
    hub().links.lock().map(|l| l.live(links::now_secs())).unwrap_or_default()
}

pub fn revoke(token: &str) {
    if let Ok(mut l) = hub().links.lock() {
        l.revoke(token);
    }
}

pub fn devices() -> Vec<Device> {
    if is_running() { discover::list() } else { Vec::new() }
}

pub fn take_notes() -> Vec<String> {
    hub().notes.lock().map(|mut n| std::mem::take(&mut *n)).unwrap_or_default()
}

/// The oldest offer waiting for an answer.
pub fn first_offer() -> Option<Offer> {
    hub().offers.lock().ok()?.first().cloned()
}

/// Accept (download it) or decline an offer.
pub fn answer_offer(id: &str, accept: bool) {
    let hub = hub();
    let offer = {
        let Ok(mut o) = hub.offers.lock() else { return };
        let Some(i) = o.iter().position(|x| x.id == id) else { return };
        o.remove(i)
    };
    if accept {
        let Ok(mut list) = TRANSFERS.lock() else { return };
        // The same link accepted again (a re-sent offer): never a second
        // writer on the same part file; carry on with the one there is.
        let part = receive::part_path(&hub.downloads, &offer);
        if let Some(t) = same_part(&list, &part) {
            drop(list);
            if !t.is_running() {
                receive::start(t, hub.clone(), save_unfinished);
            }
            hub.note(format!("{} is already being received", offer.name));
            return;
        }
        let t = Transfer::new(offer, &hub.downloads);
        list.push(t.clone());
        drop(list);
        receive::start(t, hub.clone(), save_unfinished);
        save_unfinished();
    }
}

/// An unfinished transfer that writes (or will resume into) `part`.
pub fn same_part(list: &[Arc<Transfer>], part: &Path) -> Option<Arc<Transfer>> {
    let key = |p: &Path| p.to_string_lossy().to_lowercase();
    let want = key(part);
    list.iter().find(|t| !matches!(t.state(), TState::Done(_)) && key(&t.part) == want).cloned()
}

pub fn transfers() -> Vec<Arc<Transfer>> {
    TRANSFERS.lock().map(|t| t.clone()).unwrap_or_default()
}

pub fn resume(t: &Arc<Transfer>) {
    // Its address means another device on another network.
    if paused_on().is_some() {
        hub().note("Sharing is paused on this network, so this download is too".into());
        return;
    }
    receive::start(t.clone(), hub(), save_unfinished);
}

/// Drops a transfer from the list; an unfinished one's partial file (ours)
/// is removed too.
pub fn forget(t: &Arc<Transfer>) {
    t.cancel.store(true, Ordering::SeqCst);
    if let Ok(mut v) = TRANSFERS.lock() {
        v.retain(|x| !Arc::ptr_eq(x, t));
        // Only if no other transfer still uses that part file.
        if !matches!(t.state(), TState::Done(_)) && same_part(&v, &t.part).is_none() {
            let _ = std::fs::remove_file(&t.part);
        }
    }
    save_unfinished();
}

pub fn save_unfinished() {
    let list: Vec<Offer> = transfers().iter().filter(|t| !matches!(t.state(), TState::Done(_))).map(|t| t.offer.clone()).collect();
    receive::save_unfinished(&crate::settings::config_dir(), &list);
}

/// Sends `path` to another trees. Runs in the background; the outcome comes
/// back as a note. The first time, the two trees pair (both screens show a
/// code to compare); the home key is never sent.
pub fn send_to(path: &Path, device_id: &str) {
    let hub = hub();
    let Some(dev) = discover::find(device_id) else {
        hub.note("That device isn't on the network now".into());
        return;
    };
    let Some(base) = base_url() else {
        hub.note("Turn on Tools → Share on home network first".into());
        return;
    };
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        let msg = match send_flow(&hub, &base, &dev, &path) {
            Ok(()) => format!("Sent to {}: waiting for them to accept", dev.name),
            Err(e) => format!("Couldn't send to {}: {e}", dev.name),
        };
        hub.note(msg);
    });
}

/// How often a sender asks whether the other person has pressed Pair.
const PROVE_EVERY: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 2000 });

/// Pair if needed, make sure it's really the paired device, then make the
/// link and post the sealed offer. Blocking.
pub fn send_flow(hub: &Hub, base: &str, dev: &Device, path: &Path) -> Result<(), String> {
    if !pair::id_ok(&dev.peer_id) {
        return Err(pair::UPDATE.into());
    }
    let started = Instant::now();
    let known = hub.peers.lock().ok().and_then(|p| p.get(&dev.peer_id));
    let fresh = known.is_none();
    let peer = match known {
        Some(p) => p,
        None => {
            pair::start_outgoing(hub, dev.addr, &dev.peer_id, &dev.name)?;
            if !pair::wait_for_answer(hub, &dev.peer_id) {
                return Err("pairing was cancelled".into());
            }
            hub.peers.lock().ok().and_then(|p| p.get(&dev.peer_id)).ok_or("pairing was cancelled")?
        }
    };
    // Right after pairing, the other person may still be comparing codes: it
    // says so for as long as its prompt is open.
    let exchange = loop {
        match pair::challenge(hub, dev.addr, &peer) {
            Ok(x) => break x,
            Err(pair::ProveError::Pending) if started.elapsed() < pair::PAIR_TTL + Duration::from_secs(15) => std::thread::sleep(PROVE_EVERY),
            Err(pair::ProveError::Pending) => return Err("it's busy pairing; try again in a couple of minutes".into()),
            Err(pair::ProveError::NotPaired) if fresh => {
                // Drop our half too, so the next try starts a new pairing.
                if let Ok(mut p) = hub.peers.lock() {
                    p.remove(&dev.peer_id);
                }
                return Err("they didn't press Pair".into());
            }
            Err(pair::ProveError::NotPaired) => {
                return Err("it doesn't know this computer. If trees was reset there, forget it under Tools → Shared links and send again; if not, another device may be posing as it".into())
            }
            Err(pair::ProveError::Failed(e)) => return Err(e),
        }
    };
    // Sharing stopped, or the network changed, while waiting.
    if !hub.on.load(Ordering::SeqCst) {
        return Err("sharing was turned off or paused".into());
    }
    let link = {
        let mut l = hub.links.lock().map_err(|_| "busy".to_string())?;
        l.create(path, links::now_secs(), Some(dev.name.clone()))?
    };
    let body = serde_json::json!({
        "from": hub.name(),
        "name": link.name,
        "size": link.size,
        "url": format!("{}/file", link_url(base, &link.token)),
    });
    let sealed = pair::seal_offer(&peer, &exchange, &body).ok_or("bad pair key".to_string());
    sealed.and_then(|s| pair::post_offer(dev.addr, &s)).inspect_err(|_| {
        if let Ok(mut l) = hub.links.lock() {
            l.revoke(&link.token);
        }
    })
}

/// A pairing waiting for the person to compare codes.
pub fn pairing() -> Option<PairView> {
    pair::view(&hub())
}

pub fn answer_pairing(seen: &PairView, accept: bool) {
    pair::answer(&hub(), seen, accept);
}

pub fn paired() -> Vec<Peer> {
    hub().peers.lock().map(|p| p.list()).unwrap_or_default()
}

pub fn forget_peer(id: &str) {
    if let Ok(mut p) = hub().peers.lock() {
        p.remove(id);
    }
}

#[cfg(test)]
pub fn test_dir(name: &str) -> PathBuf {
    // Under the build folder (not the system temp folder on C:).
    let d = Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("share-tests").join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_other_devices_cant_escape_downloads() {
        assert_eq!(safe_name("../../Windows/system32/evil.dll"), "evil.dll");
        assert_eq!(safe_name(r"..\..\boot.ini"), "boot.ini");
        assert_eq!(safe_name(".."), "file");
        assert_eq!(safe_name(""), "file");
        assert_eq!(safe_name("C:\\x\\a?b*.txt"), "ab.txt");
        assert_eq!(safe_name("CON.txt"), "_CON.txt");
        assert_eq!(safe_name("com1"), "_com1");
        assert_eq!(safe_name("holiday video.mp4"), "holiday video.mp4");
        assert_eq!(safe_name("trailing. . "), "trailing");
        assert!(!safe_name("a\u{0}b\nc").contains(['\0', '\n']));
        assert_eq!(safe_name("CONIN$"), "_CONIN$");
        assert_eq!(safe_name("conout$.txt"), "_conout$.txt");
        assert_eq!(safe_name("COM\u{00B9}.txt"), "_COM\u{00B9}.txt");
        assert_eq!(safe_name("lpt\u{00B2}"), "_lpt\u{00B2}");
        assert_eq!(safe_name("COM10.txt"), "COM10.txt");
        assert_eq!(safe_name("console.log"), "console.log");
    }

    #[test]
    fn one_part_file_never_has_two_transfers() {
        // Review S5: the same link accepted twice wrote one part file from two threads.
        let dir = test_dir("same-part");
        let t1 = "0123456789abcdef0123456789abcdef";
        let t2 = "fedcba9876543210fedcba9876543210";
        let offer = |id: &str, tok: &str| Offer { id: id.into(), from: "Mac".into(), name: "clip.mp4".into(), size: 10, url: format!("http://192.168.0.5:47640/s/{tok}/file") };
        let a = Transfer::paused(offer("a", t1), &dir, "test");
        let list = vec![a.clone()];
        let again = receive::part_path(&dir, &offer("b", t1));
        assert!(Arc::ptr_eq(&same_part(&list, &again).unwrap(), &a), "a second accept of the same link finds the first");
        let upper = PathBuf::from(again.to_string_lossy().to_uppercase());
        assert!(same_part(&list, &upper).is_some(), "Windows paths: case doesn't matter");
        assert!(same_part(&list, &receive::part_path(&dir, &offer("c", t2))).is_none(), "another link has its own part file");
        // A finished transfer no longer owns its part file.
        a.set(TState::Done(dir.join("clip.mp4")));
        assert!(same_part(&list, &again).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn long_names_keep_their_extension() {
        // Hunt B S5: 400 x's + ".txt" used to be saved as 180 x's, no extension.
        let long = format!("{}.txt", "x".repeat(400));
        let s = safe_name(&long);
        assert_eq!(s.chars().count(), MAX_NAME_CHARS);
        assert!(s.ends_with("xxx.txt"), "{s}");
        let uni = format!("{}.mp4", "\u{00E9}".repeat(300));
        let s = safe_name(&uni);
        assert_eq!(s.chars().count(), MAX_NAME_CHARS);
        assert!(s.ends_with("\u{00E9}.mp4"));
        // No real extension: just cut.
        let s = safe_name(&"y".repeat(300));
        assert_eq!(s, "y".repeat(MAX_NAME_CHARS));
        let s = safe_name(&format!("{}.{}", "a".repeat(100), "b".repeat(200)));
        assert_eq!(s.chars().count(), MAX_NAME_CHARS);
        // The cut never leaves a trailing dot or space before the extension.
        let s = shorten_keeping_ext(&format!("{}  .   .pdf", "a".repeat(10)), 16);
        assert_eq!(s, "aaaaaaaaaa.pdf");
        assert_eq!(shorten_keeping_ext("short.txt", 180), "short.txt");
        // Windows counts an emoji as two, and none is cut in half.
        let s = safe_name(&format!("{}.mp4", "\u{1F600}".repeat(200)));
        assert_eq!(s, format!("{}.mp4", "\u{1F600}".repeat(88)));
    }

    #[test]
    fn bidi_and_invisible_characters_are_dropped() {
        // Hunt B S6: shown as "photoexe.jpg", really ".exe".
        assert_eq!(safe_name("photo\u{202E}gpj.exe"), "photogpj.exe");
        assert_eq!(safe_name("\u{202E}txt.exe"), "txt.exe");
        for c in ['\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', '\u{200E}', '\u{200F}', '\u{061C}', '\u{200B}', '\u{FEFF}', '\u{2060}', '\u{00AD}'] {
            assert_eq!(safe_name(&format!("a{c}b.txt")), "ab.txt", "{:04X}", c as u32);
            assert_eq!(clean_label(&format!(" Mac{c} mini "), 40), "Mac mini", "{:04X}", c as u32);
        }
        // Only invisible characters: a name is still made.
        assert_eq!(safe_name("\u{202E}\u{200B}"), "file");
        // Ordinary text from other scripts and emoji stays.
        assert_eq!(safe_name("\u{0444}\u{043E}\u{0442}\u{043E} \u{05E9}\u{05DC}\u{05D5}\u{05DD} \u{1F408}.jpg"), "\u{0444}\u{043E}\u{0442}\u{043E} \u{05E9}\u{05DC}\u{05D5}\u{05DD} \u{1F408}.jpg");
        assert_eq!(clean_label("Gabe's\nLaptop\u{202E}", 40), "Gabe'sLaptop");
        assert_eq!(clean_label(&"z".repeat(90), 40).len(), 40);
    }

    #[test]
    fn only_home_network_peers() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(peer_ok(ip("127.0.0.1")));
        assert!(!peer_ok(ip("8.8.8.8")));
        assert!(!peer_ok(ip("2001:4860::8888")));
        assert!(!is_lan(ip("127.0.0.1")));
        // This computer: home Wi-Fi 192.168.0.210/24, a VPN on 10.8.0.5/24,
        // a WSL switch on 172.20.16.1/20.
        let nets = [Subnet::new(ip("192.168.0.210"), 24), Subnet::new(ip("10.8.0.5"), 24), Subnet::new(ip("172.20.16.1"), 20), Subnet::new(ip("fe80::1234"), 64)];
        let home = ip("192.168.0.210");
        assert!(peer_ok_on(ip("192.168.0.20"), home, &nets));
        assert!(peer_ok_on(ip("::ffff:192.168.0.20"), home, &nets), "IPv4-mapped");
        assert!(peer_ok_on(ip("127.0.0.1"), home, &nets));
        assert!(peer_ok_on(ip("::1"), home, &nets));
        // Private, but not the home network the server is on.
        assert!(!peer_ok_on(ip("192.168.1.20"), home, &nets), "next subnet over");
        assert!(!peer_ok_on(ip("10.8.0.9"), home, &nets), "the VPN's network");
        assert!(!peer_ok_on(ip("172.20.20.2"), home, &nets), "the WSL switch");
        assert!(!peer_ok_on(ip("10.0.0.5"), home, &nets));
        assert!(!peer_ok_on(ip("8.8.8.8"), home, &nets));
        // A server bound on loopback (tests) answers only this computer.
        assert!(!peer_ok_on(ip("192.168.0.20"), ip("127.0.0.1"), &nets));
        // Prefix edges.
        let n = Subnet::new(ip("10.1.2.3"), 0);
        assert!(n.contains(ip("8.8.8.8")) && !n.contains(ip("::1")));
        assert!(Subnet::new(ip("10.1.2.3"), 32).contains(ip("10.1.2.3")));
        assert!(!Subnet::new(ip("10.1.2.3"), 32).contains(ip("10.1.2.4")));
        assert!(Subnet::new(ip("fe80::1234"), 64).contains(ip("fe80::9")));
        assert!(!Subnet::new(ip("fe80::1234"), 64).contains(ip("fe81::9")));
        // This machine's own subnets are private ones with real prefixes.
        for s in local_subnets() {
            assert!(is_lan(s.addr) && s.contains(s.addr), "{s:?}");
        }
    }

    #[test]
    fn keys_are_easy_to_type_and_compare_safely() {
        let k = new_key();
        assert_eq!(k.len(), 10);
        assert!(!k.contains(['0', 'O', '1', 'I']));
        assert!(same(&k, &k.clone()));
        assert!(!same(&k, &new_key()));
        assert!(!same("ABC", "ABCD"));
    }

    #[test]
    fn easy_home_keys_are_refused() {
        for bad in ["", "ABC", "K7RWP3XHT", "AAAAAAAAAA", "ABABABABAB", "1234567890", "ABCDEFGHJK", "0987654321", "PASSWORD123", "myqwerty99", "2125551234", "ABCD-EFGH-9", "K7RWP3XHT\u{00E9}"] {
            assert!(key_problem(bad).is_some(), "{bad}");
        }
        for good in ["K7RWP3XHTM", "k7rwp3xhtm", "TESTKEY234"] {
            assert!(key_problem(good).is_none(), "{good}");
        }
        for _ in 0..2000 {
            assert!(key_problem(&new_key()).is_none());
        }
    }

    /// The other tests use the names, so they'd pass with any number. What's
    /// here is decided: change it only on purpose, and here too.
    #[test]
    fn the_limits_are_the_decided_ones() {
        let secs = Duration::from_secs;
        assert_eq!((MAX_FAILS, MAX_LINK_MISSES, GUARD_CAP), (8, 40, 1024));
        assert_eq!((WINDOW, LOCKOUT, PAIR_QUIET, ENABLE_WINDOW), (secs(600), secs(600), secs(600), secs(120)));
        assert_eq!((MIN_KEY, MAX_NAME_CHARS, UPLOAD_RESERVE), (10, 180, 536_870_912));
        assert_eq!((netid::MAX_NETWORKS, server::MAX_OFFERS), (20, 20));
    }

    #[test]
    fn a_lockout_and_a_cancelled_pairing_last_their_time() {
        let (ip, t0): (IpAddr, _) = ("192.168.1.9".parse().unwrap(), Instant::now());
        let at = |s| t0 + Duration::from_secs(s);
        let mut g = Guard::default();
        (0..8).for_each(|_| g.fail(ip, t0));
        (0..40).for_each(|_| g.link_miss(ip, t0));
        g.pair_declined(ip, t0);
        assert!(g.blocked(ip, at(599)) && g.links_blocked(ip, at(599)) && g.pair_quiet(ip, at(599)));
        assert!(!g.blocked(ip, at(600)) && !g.links_blocked(ip, at(600)) && !g.pair_quiet(ip, at(600)));
        // Failures count together for as long.
        for (last, locked) in [(599, true), (600, false)] {
            let mut g = Guard::default();
            (0..7).for_each(|_| g.fail(ip, t0));
            g.fail(ip, at(last));
            assert_eq!(g.blocked(ip, at(last)), locked, "{last}");
        }
    }

    #[test]
    fn turning_sharing_on_counts_for_two_minutes() {
        let t0 = Instant::now();
        assert!(just_enabled(Some(t0), t0 + Duration::from_secs(119)));
        assert!(!just_enabled(Some(t0), t0 + Duration::from_secs(120)) && !just_enabled(None, t0));
    }

    #[test]
    fn failed_attempts_lock_an_address_out() {
        let mut g = Guard::default();
        let ip: IpAddr = "192.168.1.9".parse().unwrap();
        let other: IpAddr = "192.168.1.10".parse().unwrap();
        let t0 = Instant::now();
        for i in 0..MAX_FAILS - 1 {
            g.fail(ip, t0 + Duration::from_secs(i as u64));
        }
        assert!(!g.blocked(ip, t0 + Duration::from_secs(10)));
        g.fail(ip, t0 + Duration::from_secs(11));
        assert!(g.blocked(ip, t0 + Duration::from_secs(12)));
        assert!(!g.blocked(other, t0 + Duration::from_secs(12)), "only the guessing address");
        assert!(!g.blocked(ip, t0 + Duration::from_secs(12) + LOCKOUT), "the lockout ends");
        // Slow failures spread over windows never lock.
        let mut g = Guard::default();
        for i in 0..MAX_FAILS * 3 {
            g.fail(ip, t0 + WINDOW * i / 2);
        }
        assert!(!g.blocked(ip, t0 + WINDOW * MAX_FAILS * 2));
    }

    #[test]
    fn dead_links_lock_only_links_and_the_tables_stay_bounded() {
        let ip: IpAddr = "192.168.1.9".parse().unwrap();
        let t0 = Instant::now();
        let mut g = Guard::default();
        for _ in 0..MAX_LINK_MISSES - 1 {
            g.link_miss(ip, t0);
        }
        assert!(!g.links_blocked(ip, t0) && !g.blocked(ip, t0));
        g.link_miss(ip, t0);
        assert!(g.links_blocked(ip, t0), "a token scan is stopped");
        assert!(!g.blocked(ip, t0), "the key routes stay open");
        // One device rotating IPv6 addresses inside its /64 is one address.
        let mut g = Guard::default();
        for i in 0..MAX_FAILS {
            g.fail(IpAddr::V6(std::net::Ipv6Addr::new(0xfd00, 0, 0, 1, i as u16, 7, 8, 9)), t0);
        }
        assert!(g.blocked("fd00:0:0:1::1234".parse().unwrap(), t0));
        assert!(!g.blocked("fd00:0:0:2::1".parse().unwrap(), t0));
        assert_eq!(strike_key("::ffff:10.0.0.1".parse().unwrap()), "10.0.0.1".parse::<IpAddr>().unwrap());
        // Many addresses inside the window: the table doesn't grow past its cap,
        // and an address that is locked stays locked.
        let mut g = Guard::default();
        for _ in 0..MAX_FAILS {
            g.fail(ip, t0);
        }
        for i in 0..(GUARD_CAP as u32 * 3) {
            let other = IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + i));
            g.fail(other, t0 + Duration::from_millis(i as u64));
            g.link_miss(other, t0 + Duration::from_millis(i as u64));
        }
        assert!(g.tracked() <= GUARD_CAP * 2, "{}", g.tracked());
        assert!(g.blocked(ip, t0 + Duration::from_secs(5)));
    }

    #[test]
    fn uploads_leave_room_on_the_drive() {
        assert!(upload_fits(1024, UPLOAD_RESERVE + 1024));
        assert!(!upload_fits(1025, UPLOAD_RESERVE + 1024));
        assert!(!upload_fits(u64::MAX, u64::MAX));
        assert!(!upload_fits(0, 0));
    }

    #[test]
    fn finished_files_never_overwrite() {
        let d = test_dir("finish");
        std::fs::write(d.join("a.txt"), b"theirs").unwrap();
        let part = d.join("a.txt.x.trees-part");
        std::fs::write(&part, b"mine").unwrap();
        let out = finish_part(&part, &d, "a.txt").unwrap();
        assert_eq!(out, d.join("a (2).txt"));
        assert_eq!(std::fs::read(d.join("a.txt")).unwrap(), b"theirs");
        assert_eq!(std::fs::read(&out).unwrap(), b"mine");
        assert!(!part.exists());
        // Marked for Windows as coming from another device; the file next to it isn't.
        #[cfg(windows)]
        {
            let mark = |f: &str| std::fs::read_to_string(format!("{}:Zone.Identifier", d.join(f).display()));
            assert_eq!(mark("a (2).txt").unwrap(), "[ZoneTransfer]\r\nZoneId=3\r\n");
            assert!(mark("a.txt").is_err());
        }
        std::fs::remove_dir_all(&d).ok();
    }

    fn test_hub(dir: &Path, key: &str, name: &str) -> (Arc<Hub>, Arc<server::Server>, SocketAddr) {
        let hub = Arc::new(Hub::new(links::LinkStore::load(dir.join(format!("{name}-links.json"))), dir.join(format!("{name}-Downloads")), key, name));
        let (server, addr) = server::serve(hub.clone(), "127.0.0.1:0".parse().unwrap()).unwrap();
        (hub, server, addr)
    }

    fn device_for(hub: &Hub, addr: SocketAddr, name: &str) -> Device {
        Device { id: "dev".into(), name: name.into(), addr, fullname: format!("{name}._trees._tcp.local."), peer_id: hub.peers.lock().unwrap().me() }
    }

    /// Answers both prompts once both show a code; returns the codes.
    fn confirm_both(a: &Hub, b: &Hub, accept: bool) -> (String, String) {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            if let (Some(va), Some(vb)) = (pair::view(a), pair::view(b)) {
                assert!(!va.incoming && vb.incoming);
                // B first: a cancel by A takes B's prompt away.
                pair::answer(b, &vb, accept);
                pair::answer(a, &va, accept);
                return (va.code, vb.code);
            }
            assert!(Instant::now() < until, "no pairing prompt");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Review S1: Send to pairs once (same code on both screens), then
    /// proves the device and seals the offer. The home key never goes out.
    #[test]
    fn send_to_pairs_once_and_never_sends_the_home_key() {
        let d = test_dir("pairing");
        let (a, sa, addr_a) = test_hub(&d, "AAAAKEY234", "Desk");
        let (b, sb, addr_b) = test_hub(&d, "BBBBKEY234", "Mac mini");
        let file = d.join("clip.mp4");
        std::fs::write(&file, b"frames").unwrap();
        let base = format!("http://{addr_a}");
        let dev_b = device_for(&b, addr_b, "Mac mini");

        // First send: pairing.
        let t = std::thread::spawn({
            let (a, base, dev_b, file) = (a.clone(), base.clone(), dev_b.clone(), file.clone());
            move || send_flow(&a, &base, &dev_b, &file)
        });
        let (ca, cb) = confirm_both(&a, &b, true);
        assert_eq!(ca, cb, "both screens show the same code");
        assert_eq!(ca.len(), 7);
        t.join().unwrap().unwrap();
        let offers = b.offers.lock().unwrap().clone();
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].from, "Desk", "the name confirmed when pairing");
        assert_eq!(offers[0].name, "clip.mp4");
        let ka = a.peers.lock().unwrap().get(&dev_b.peer_id).unwrap().key;
        let kb = b.peers.lock().unwrap().get(&a.peers.lock().unwrap().me()).unwrap().key;
        assert_eq!(ka, kb);

        // Second send: no prompt.
        b.offers.lock().unwrap().clear();
        send_flow(&a, &base, &dev_b, &file).unwrap();
        assert_eq!(b.offers.lock().unwrap().len(), 1);
        assert!(pair::view(&a).is_none() && pair::view(&b).is_none());

        // A replayed offer is refused.
        let peer = a.peers.lock().unwrap().get(&dev_b.peer_id).unwrap();
        let exchange = pair::challenge(&a, addr_b, &peer).unwrap();
        let body = serde_json::json!({"name": "x", "size": 1, "url": format!("{base}/s/{}/file", links::new_token())});
        let sealed = pair::seal_offer(&peer, &exchange, &body).unwrap();
        pair::post_offer(addr_b, &sealed).unwrap();
        assert!(pair::post_offer(addr_b, &sealed).is_err(), "replay");

        // Someone else announcing as the Mac mini (same id, their own server)
        // can't prove it, and gets no link.
        let (c, sc, addr_c) = test_hub(&d, "CCCCKEY234", "Mac mini");
        let mut fake = dev_b.clone();
        fake.addr = addr_c;
        let links_before = a.links.lock().unwrap().live(links::now_secs()).len();
        assert!(send_flow(&a, &base, &fake, &file).is_err());
        assert_eq!(a.links.lock().unwrap().live(links::now_secs()).len(), links_before, "no link for an impostor");
        assert!(c.offers.lock().unwrap().is_empty());

        sa.unblock();
        sb.unblock();
        sc.unblock();
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn cancelling_a_pairing_takes_the_prompt_off_the_other_screen() {
        let d = test_dir("cancel");
        let (a, sa, _) = test_hub(&d, "AAAAKEY234", "Desk");
        let (b, sb, addr_b) = test_hub(&d, "BBBBKEY234", "Mac mini");
        let b_id = b.peers.lock().unwrap().me();
        pair::start_outgoing(&a, addr_b, &b_id, "Mac mini").unwrap();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let id = a.peers.lock().unwrap().me();
        // Nobody without the pairing's key can.
        let forged = serde_json::json!({"id": id, "sig": "00".repeat(32)});
        assert_eq!(pair::on_cancel(&b, &forged, ip).unwrap_err().0, 400);
        assert!(!pair::view(&b).unwrap().again);
        pair::answer(&a, &pair::view(&a).unwrap(), false);
        let until = Instant::now() + Duration::from_secs(20);
        while pair::view(&b).is_some() {
            assert!(Instant::now() < until, "B still asks");
            std::thread::sleep(Duration::from_millis(20));
        }
        // A can try again at once, and B says if it knows A already.
        b.peers.lock().unwrap().add(Peer { id, name: "Desk".into(), key: "00".repeat(32) });
        pair::start_outgoing(&a, addr_b, &b_id, "Mac mini").unwrap();
        assert!(pair::view(&b).unwrap().again);
        sa.unblock();
        sb.unblock();
        std::fs::remove_dir_all(&d).ok();
    }

    /// Pairs two hubs without the prompts.
    fn pair_up(a: &Hub, b: &Hub) {
        let key = links::new_token() + &links::new_token();
        let id = |h: &Hub| h.peers.lock().unwrap().me();
        a.peers.lock().unwrap().add(Peer { id: id(b), name: b.name(), key: key.clone() });
        b.peers.lock().unwrap().add(Peer { id: id(a), name: a.name(), key });
    }

    /// A device that passes every request on to `to` and every answer back,
    /// writing down all of it.
    fn relay(to: SocketAddr) -> (SocketAddr, Arc<Mutex<Vec<(String, u16, String)>>>) {
        use std::io::Read;
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        let handler = move |req: &mut http::Request<'_>| {
            let (url, mut body) = (req.url().to_string(), String::new());
            req.body().read_to_string(&mut body).unwrap();
            let r = match ureq::request("POST", &format!("http://{to}{url}")).send_string(&body) {
                Ok(r) | Err(ureq::Error::Status(_, r)) => r,
                Err(e) => panic!("{e}"),
            };
            let (status, answer) = (r.status(), r.into_string().unwrap());
            l.lock().unwrap().push((url, status, format!("{body}\n{answer}")));
            http::Response::new(status, answer.into_bytes())
        };
        let server = http::serve("127.0.0.1:0".parse().unwrap(), Arc::new(|_, _| true), Arc::new(handler)).unwrap();
        let addr = server.server_addr();
        // It lives as long as the tests.
        std::mem::forget(server);
        (addr, log)
    }

    /// Someone announcing the paired computer's id at their own address, and
    /// passing everything on to the real one, gets no proof and no link.
    #[test]
    fn a_relaying_impostor_gets_neither_a_proof_nor_a_link() {
        let d = test_dir("relay");
        let (a, sa, addr_a) = test_hub(&d, "AAAAKEY234", "Desk");
        let (b, sb, addr_b) = test_hub(&d, "BBBBKEY234", "Mac mini");
        pair_up(&a, &b);
        let file = d.join("clip.mp4");
        std::fs::write(&file, b"frames").unwrap();
        let base = format!("http://{addr_a}");
        let (addr_m, log) = relay(addr_b);
        assert!(send_flow(&a, &base, &device_for(&b, addr_m, "Mac mini"), &file).is_err());
        let seen = log.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!((seen[0].0.as_str(), seen[0].1), ("/api/peer/prove", 401));
        assert!(!seen[0].2.contains("\"proof\""), "{seen:?}");
        assert!(a.links.lock().unwrap().live(links::now_secs()).is_empty(), "no link was made");
        assert!(b.offers.lock().unwrap().is_empty());
        // Straight to the real one it works.
        send_flow(&a, &base, &device_for(&b, addr_b, "Mac mini"), &file).unwrap();
        assert_eq!(b.offers.lock().unwrap().len(), 1);
        sa.unblock();
        sb.unblock();
        std::fs::remove_dir_all(&d).ok();
    }

    /// A device in the middle that pairs with each side itself can't make the
    /// codes match.
    #[test]
    fn a_device_in_the_middle_with_its_own_keys_shows_different_codes() {
        let d = test_dir("middle");
        let (a, sa, _) = test_hub(&d, "AAAAKEY234", "Desk");
        let (b, sb, addr_b) = test_hub(&d, "BBBBKEY234", "Mac mini");
        // M answers A as "Mac mini" (with its id) and pairs with B as "Desk".
        let (m1, s1, addr_m) = test_hub(&d, "CCCCKEY234", "Mac mini");
        let (m2, s2, _) = test_hub(&d, "DDDDKEY234", "Desk");
        *m1.peers.lock().unwrap() = pair::Peers::with_id(&b.peers.lock().unwrap().me());
        *m2.peers.lock().unwrap() = pair::Peers::with_id(&a.peers.lock().unwrap().me());
        let b_id = b.peers.lock().unwrap().me();
        pair::start_outgoing(&a, addr_m, &b_id, "Mac mini").unwrap();
        pair::start_outgoing(&m2, addr_b, &b_id, "Mac mini").unwrap();
        let (va, vb) = (pair::view(&a).unwrap(), pair::view(&b).unwrap());
        assert_eq!((va.peer_id.as_str(), vb.name.as_str()), (b_id.as_str(), "Desk"));
        assert_ne!(va.code, vb.code);
        for s in [sa, sb, s1, s2] {
            s.unblock();
        }
        std::fs::remove_dir_all(&d).ok();
    }

    /// The second person takes their time: asking again and again meanwhile
    /// isn't guessing.
    #[test]
    fn a_slow_second_person_can_still_press_pair() {
        let d = test_dir("slow-pair");
        let (a, sa, addr_a) = test_hub(&d, "AAAAKEY234", "Desk");
        let (b, sb, addr_b) = test_hub(&d, "BBBBKEY234", "Mac mini");
        let file = d.join("clip.mp4");
        std::fs::write(&file, b"frames").unwrap();
        let dev_b = device_for(&b, addr_b, "Mac mini");
        let t = std::thread::spawn({
            let a = a.clone();
            move || send_flow(&a, &format!("http://{addr_a}"), &dev_b, &file)
        });
        let until = Instant::now() + Duration::from_secs(20);
        let (va, vb) = loop {
            if let (Some(va), Some(vb)) = (pair::view(&a), pair::view(&b)) {
                break (va, vb);
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(20));
        };
        pair::answer(&a, &va, true);
        // Asking every 50 ms (in tests): far more often than MAX_FAILS.
        std::thread::sleep(Duration::from_secs(2));
        assert!(!t.is_finished());
        assert!(!b.guard().blocked("127.0.0.1".parse().unwrap(), Instant::now()));
        pair::answer(&b, &vb, true);
        t.join().unwrap().unwrap();
        assert_eq!(b.offers.lock().unwrap().len(), 1);
        sa.unblock();
        sb.unblock();
        std::fs::remove_dir_all(&d).ok();
    }

    /// Cancel there ends the wait here at once.
    #[test]
    fn a_declined_pairing_ends_the_send() {
        let d = test_dir("declined");
        let (a, sa, addr_a) = test_hub(&d, "AAAAKEY234", "Desk");
        let (b, sb, addr_b) = test_hub(&d, "BBBBKEY234", "Mac mini");
        let file = d.join("clip.mp4");
        std::fs::write(&file, b"frames").unwrap();
        let dev_b = device_for(&b, addr_b, "Mac mini");
        let t = std::thread::spawn({
            let a = a.clone();
            move || send_flow(&a, &format!("http://{addr_a}"), &dev_b, &file)
        });
        let until = Instant::now() + Duration::from_secs(20);
        while pair::view(&a).is_none() || pair::view(&b).is_none() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(20));
        }
        pair::answer(&b, &pair::view(&b).unwrap(), false);
        pair::answer(&a, &pair::view(&a).unwrap(), true);
        assert!(t.join().unwrap().unwrap_err().contains("didn't press Pair"));
        assert!(a.peers.lock().unwrap().list().is_empty(), "no half pairing left: the next send pairs again");
        assert!(!b.guard().blocked("127.0.0.1".parse().unwrap(), Instant::now()));
        sa.unblock();
        sb.unblock();
        std::fs::remove_dir_all(&d).ok();
    }

    /// A trees that knows nothing of pairing: the message says what to do.
    #[test]
    fn an_older_receiver_gets_a_clear_message() {
        let d = test_dir("old-receiver");
        let (a, sa, addr_a) = test_hub(&d, "AAAAKEY234", "Desk");
        let file = d.join("x.bin");
        std::fs::write(&file, b"x").unwrap();
        let base = format!("http://{addr_a}");
        for status in [401, 404, 426] {
            let old = http::serve("127.0.0.1:0".parse().unwrap(), Arc::new(|_, _| true), Arc::new(move |_: &mut http::Request<'_>| http::Response::new(status, Vec::new()))).unwrap();
            let mut dev = Device { id: "f".into(), name: "Old".into(), addr: old.server_addr(), fullname: "x".into(), peer_id: links::new_token() };
            assert!(send_flow(&a, &base, &dev, &file).unwrap_err().contains("update trees on the other computer"));
            // 0.4.0 announces no id at all.
            dev.peer_id = String::new();
            assert!(send_flow(&a, &base, &dev, &file).unwrap_err().contains("update trees on the other computer"));
        }
        sa.unblock();
        std::fs::remove_dir_all(&d).ok();
    }

    /// Review S1: whatever a fake device answers, it never sees the home key.
    #[test]
    fn a_fake_device_never_sees_the_home_key() {
        use std::io::{Read, Write};
        let d = test_dir("fake-device");
        let (a, sa, addr_a) = test_hub(&d, "AAAAKEY234", "Desk");
        let file = d.join("x.bin");
        std::fs::write(&file, b"x").unwrap();
        // A "device" that records everything and answers like a trees would
        // to a hello, then refuses.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let fake_addr = l.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<u8>::new()));
        let rec = seen.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten().take(4) {
                let mut c = c;
                c.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                let mut buf = vec![0u8; 65536];
                let n = c.read(&mut buf).unwrap_or(0);
                rec.lock().unwrap().extend_from_slice(&buf[..n]);
                let _ = c.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        let dev = Device { id: "f".into(), name: "Gabe's Laptop".into(), addr: fake_addr, fullname: "x".into(), peer_id: links::new_token() };
        assert!(send_flow(&a, &format!("http://{addr_a}"), &dev, &file).is_err());
        let got = String::from_utf8_lossy(&seen.lock().unwrap()).into_owned();
        assert!(got.contains("/api/pair/hello"), "{got}");
        assert!(!got.contains("AAAAKEY234") && !got.contains(server::KEY_HEADER), "{got}");
        assert!(a.links.lock().unwrap().live(links::now_secs()).is_empty());
        sa.unblock();
        std::fs::remove_dir_all(&d).ok();
    }

    /// Cancel on either side: nothing is stored.
    #[test]
    fn a_cancelled_pairing_stores_nothing() {
        let d = test_dir("pair-cancel");
        let (a, sa, _) = test_hub(&d, "AAAAKEY234", "Desk");
        let (b, sb, addr_b) = test_hub(&d, "BBBBKEY234", "Laptop");
        let dev_b = device_for(&b, addr_b, "Laptop");
        let t = std::thread::spawn({
            let (a, dev_b) = (a.clone(), dev_b.clone());
            move || {
                pair::start_outgoing(&a, dev_b.addr, &dev_b.peer_id, &dev_b.name).unwrap();
                pair::wait_for_answer(&a, &dev_b.peer_id)
            }
        });
        confirm_both(&a, &b, false);
        assert!(!t.join().unwrap());
        assert!(a.peers.lock().unwrap().list().is_empty() && b.peers.lock().unwrap().list().is_empty());
        // And that address can't pop the prompt up again right away.
        let again = serde_json::json!({"v": pair::VERSION, "id": a.peers.lock().unwrap().me(), "commit": pair::hex(&[1u8; 32])});
        assert_eq!(pair::on_hello(&b, &again, "127.0.0.1".parse().unwrap()).unwrap_err().0, 409);
        sa.unblock();
        sb.unblock();
        std::fs::remove_dir_all(&d).ok();
    }

    /// A reveal that doesn't match the hello's commitment ends the pairing.
    #[test]
    fn a_pairing_reveal_must_match_its_commitment() {
        let d = test_dir("pair-commit");
        let (b, sb, _) = test_hub(&d, "BBBBKEY234", "Laptop");
        let ip: IpAddr = "192.168.1.5".parse().unwrap();
        let id = links::new_token();
        let hello = serde_json::json!({"v": pair::VERSION, "id": id, "name": "Evil", "commit": pair::hex(&[7u8; 32])});
        pair::on_hello(&b, &hello, ip).unwrap();
        assert!(pair::on_reveal(&b, &serde_json::json!({"id": id, "pub": pair::hex(&[9u8; 32])}), ip).is_err());
        assert!(pair::view(&b).is_none());
        sb.unblock();
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn upload_parts_are_recognised_and_only_stale_ones_swept() {
        assert!(is_upload_part(".0123456789ab.trees-upload"));
        assert!(!is_upload_part("0123456789ab.trees-upload"));
        assert!(!is_upload_part(".0123456789AB.trees-upload"));
        assert!(!is_upload_part(".holiday.trees-upload"));
        assert!(!is_upload_part("photo.jpg"));
        let d = test_dir("sweep");
        std::fs::write(d.join(".0123456789ab.trees-upload"), b"part").unwrap();
        std::fs::write(d.join("mine.trees-upload"), b"user file").unwrap();
        assert_eq!(sweep_upload_parts(&d, Duration::from_secs(3600)), 0, "fresh parts stay");
        assert_eq!(sweep_upload_parts(&d, Duration::ZERO), 1);
        assert!(d.join("mine.trees-upload").exists(), "other names are never touched");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn reservations_add_up_and_are_given_back() {
        let d = test_dir("reserve");
        let hub = Hub::new(links::LinkStore::load(d.join("l.json")), d.join("dl"), "K", "n");
        *hub.fake_free.lock().unwrap() = Some(UPLOAD_RESERVE + 100);
        let mut r1 = hub.reserve(60).unwrap();
        assert!(hub.reserve(60).is_none());
        r1.wrote(30);
        assert_eq!(*hub.reserved.lock().unwrap(), 30);
        drop(r1);
        assert_eq!(*hub.reserved.lock().unwrap(), 0);
        assert!(hub.reserve(100).is_some());
        std::fs::remove_dir_all(&d).ok();
    }
}
