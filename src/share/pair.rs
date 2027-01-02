//! Pairing with another trees, so "Send to" never hands out the home key.
//!
//! Devices found over mDNS are not trusted: anyone on the Wi-Fi can announce
//! `_trees._tcp` under any name and id. So the first Send to a device pairs
//! with it once. A is the trees that sends, B the one that receives:
//! 1. `hello`: A sends its id and a commitment (a hash) to a fresh X25519
//!    key; B answers with its id and a commitment to a fresh key of its own.
//! 2. `reveal`: A sends its key; B checks it against A's commitment, then
//!    answers with its key, which A checks against B's commitment.
//! 3. Both work out the shared secret and show the same six-digit code. The
//!    person checks the codes match and presses Pair on both screens; each
//!    side then keeps a key for the other (`share_peers.json`).
//!
//! The odds. Both keys are promised before either is shown, so nobody, a
//! device in the middle included, can pick a key after seeing the other
//! side's. The code can't be known before the reveal, and the reveal is what
//! puts a code on B's screen. So a hello that is abandoned teaches nothing,
//! and each guess at a matching code is one prompt a person sees, right once
//! in 1 000 000. At most `MAX_CODES` prompts from others are shown per
//! `WINDOW` (`MAX_CODES_PER_ADDR` from one address), which leaves 12 in a
//! million (about 1 in 83 000) per ten minutes of prompts nobody asked for,
//! and then somebody still has to press Pair.
//!
//! After that, every Send to is:
//! 1. A asks B to prove itself. The request is signed with a key made from the
//!    pair key and names both ids, a fresh nonce and the address and port A
//!    connected to. B answers only a paired trees, and only if that address is
//!    the one the request came in on, so a request passed on by another device
//!    gets nothing.
//! 2. B's proof covers all of that and a fresh nonce of B's.
//! 3. A posts the offer (the share link is in it) encrypted and authenticated
//!    (ChaCha20-Poly1305) with a key made for this one exchange from the pair
//!    key and both nonces. B takes one offer per proof, within a minute, so
//!    nothing can be replayed and the clocks don't matter.
//!
//! Every purpose and direction has its own key (HKDF). The pair key itself
//! never goes over the network.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ring::aead::{self, LessSafeKey, UnboundKey, CHACHA20_POLY1305};
use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::rand::SystemRandom;
use ring::{hkdf, hmac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{strike_key, Hub, WINDOW};

/// The version of all of this. Another one can't pair or send: it is told to
/// update.
pub const VERSION: u64 = 2;
/// What the person reads when the other side is too old.
pub const UPDATE: &str = "it runs an older trees: update trees on the other computer, then send again";

/// How long a pairing waits for both people to press Pair.
pub const PAIR_TTL: Duration = Duration::from_secs(120);
/// How long a hello waits for its reveal (which follows at once).
pub const HELLO_TTL: Duration = Duration::from_secs(10);
/// Hellos waiting for a reveal, one per address. Past this the oldest goes,
/// so strangers' hellos never keep a real one out.
pub const MAX_HELLOS: usize = 8;
/// Codes other devices may put on this screen per `WINDOW`: see the odds above.
pub const MAX_CODES: usize = 12;
pub const MAX_CODES_PER_ADDR: usize = 4;
/// How long after its proof an offer is taken.
pub const PROOF_TTL: Duration = Duration::from_secs(60);
const MAX_PROOFS: usize = 32;
/// A sealed offer is longer than its nonce and tag.
const SEALED_MIN: usize = aead::NONCE_LEN + aead::MAX_TAG_LEN;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Peer {
    pub id: String,
    pub name: String,
    /// 32 bytes, hex. Only for signing; never sent.
    pub key: String,
}

#[derive(Default, Serialize, Deserialize)]
struct PeerFile {
    me: String,
    peers: Vec<Peer>,
}

/// This trees' id and the devices it has paired with.
pub struct Peers {
    path: Option<PathBuf>,
    file: PeerFile,
}

pub fn new_id() -> String {
    super::links::new_token()
}

pub fn id_ok(id: &str) -> bool {
    super::links::token_shape_ok(id)
}

impl Peers {
    pub fn in_memory() -> Peers {
        Peers { path: None, file: PeerFile { me: new_id(), peers: Vec::new() } }
    }

    #[cfg(test)]
    pub fn with_id(me: &str) -> Peers {
        Peers { path: None, file: PeerFile { me: me.into(), peers: Vec::new() } }
    }

    pub fn load(path: PathBuf) -> Peers {
        let mut file: PeerFile = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        file.peers.retain(|p| id_ok(&p.id) && unhex(&p.key).is_some_and(|k| k.len() == 32));
        let fresh = !id_ok(&file.me);
        if fresh {
            file.me = new_id();
        }
        let p = Peers { path: Some(path), file };
        if fresh {
            p.save();
        }
        p
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        if let Some(d) = path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Ok(t) = serde_json::to_string_pretty(&self.file) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, t).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    pub fn me(&self) -> String {
        self.file.me.clone()
    }

    pub fn get(&self, id: &str) -> Option<Peer> {
        self.file.peers.iter().find(|p| p.id == id).cloned()
    }

    pub fn list(&self) -> Vec<Peer> {
        self.file.peers.clone()
    }

    pub fn add(&mut self, p: Peer) {
        self.file.peers.retain(|x| x.id != p.id);
        self.file.peers.push(p);
        self.save();
    }

    pub fn remove(&mut self, id: &str) {
        self.file.peers.retain(|x| x.id != id);
        self.save();
    }
}

// ---------------------------------------------------------------- the pairing in progress

/// A pairing whose code is on the screen, waiting for the person.
pub struct Pairing {
    /// Started by the other device.
    pub incoming: bool,
    pub peer_id: String,
    pub name: String,
    /// The other device (its port only when the pairing started here).
    addr: SocketAddr,
    created: Instant,
    code: String,
    key: String,
}

impl Pairing {
    fn expired(&self) -> bool {
        self.created.elapsed() > PAIR_TTL
    }
}

/// B: a hello waiting for its reveal. Nothing is shown for it yet.
struct Hello {
    id: String,
    name: String,
    ip: IpAddr,
    created: Instant,
    commit: Vec<u8>,
    secret: EphemeralPrivateKey,
    my_pub: Vec<u8>,
}

/// What other devices have asked for lately.
#[derive(Default)]
pub struct Hellos {
    waiting: Vec<Hello>,
    /// Codes put on this screen by others: from where and when.
    codes: Vec<(IpAddr, Instant)>,
}

impl Hellos {
    /// Another code may be shown for `ip`.
    fn room(&mut self, ip: IpAddr, now: Instant) -> Result<(), Refusal> {
        self.codes.retain(|(_, t)| now.duration_since(*t) < WINDOW);
        if self.codes.iter().filter(|(k, _)| *k == strike_key(ip)).count() >= MAX_CODES_PER_ADDR {
            return Err((429, "too many pairings from that computer; try again in a few minutes".into()));
        }
        if self.codes.len() >= MAX_CODES {
            return Err((429, "too many pairings there; try again in a few minutes, or send from that computer first".into()));
        }
        Ok(())
    }
}

/// What the app shows while a pairing waits for the person.
#[derive(Clone, Debug, PartialEq)]
pub struct PairView {
    pub incoming: bool,
    pub peer_id: String,
    pub name: String,
    pub code: String,
    /// This trees is paired with that device already; Pair replaces that.
    pub again: bool,
}

pub fn view(hub: &Hub) -> Option<PairView> {
    let mut slot = hub.pairing.lock().ok()?;
    if slot.as_ref().is_some_and(|p| p.expired()) {
        *slot = None;
    }
    slot.as_ref().map(|p| PairView {
        incoming: p.incoming,
        peer_id: p.peer_id.clone(),
        name: p.name.clone(),
        code: p.code.clone(),
        again: hub.peers.lock().is_ok_and(|l| l.get(&p.peer_id).is_some()),
    })
}

/// The person pressed Pair (or Cancel) after comparing the codes. `seen` is
/// what was on the screen: the answer counts for that code and no other.
pub fn answer(hub: &Hub, seen: &PairView, accept: bool) {
    let Ok(mut slot) = hub.pairing.lock() else { return };
    if slot.as_ref().is_none_or(|p| p.peer_id != seen.peer_id || p.code != seen.code || p.incoming != seen.incoming) {
        return;
    }
    let p = slot.take().unwrap();
    if !accept && p.incoming {
        hub.guard().pair_declined(p.addr.ip(), Instant::now());
    }
    if !accept && !p.incoming {
        // Take the prompt off the other screen too. If that doesn't arrive,
        // it goes by itself after `PAIR_TTL`.
        if let (Some(me), addr, key) = (my_id(hub), p.addr, p.key.clone()) {
            std::thread::spawn(move || {
                if let Some(sig) = sign(&key, CANCEL, &cancel_text(&me)) {
                    let _ = post(addr, "/api/pair/cancel", &json!({"id": me, "sig": sig}));
                }
            });
        }
    }
    if accept && !p.expired() {
        if let Ok(mut peers) = hub.peers.lock() {
            peers.add(Peer { id: p.peer_id, name: p.name, key: p.key });
        }
    }
    drop(slot);
    hub.repaint();
}

// ---------------------------------------------------------------- crypto bits

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Up to 64 KB of hex (more than any request here may carry).
pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || s.len() > 1 << 16 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn hex32(v: &Value) -> Option<Vec<u8>> {
    v.as_str().filter(|s| s.len() == 64).and_then(unhex)
}

fn ephemeral() -> Result<(EphemeralPrivateKey, Vec<u8>), String> {
    let secret = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new()).map_err(|_| "no random numbers".to_string())?;
    let public = secret.compute_public_key().map_err(|_| "no key".to_string())?.as_ref().to_vec();
    Ok((secret, public))
}

/// The promise of a key, made before the other side's is seen. The role and
/// the id are in it, so one side's promise can't be handed back as the other's.
fn commitment(role: &str, id: &str, public: &[u8]) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(format!("trees-pair-{VERSION}\n{role}\n{id}\n"));
    h.update(public);
    h.finalize().to_vec()
}

/// The two ends of a pairing, the starting one first: (id, public key).
type Ends<'a> = [(&'a str, &'a [u8]); 2];

/// The code both screens show and the key both sides keep, from the shared
/// secret, both ids and both public keys.
fn derive(secret: EphemeralPrivateKey, their_pub: &[u8], ends: Ends<'_>) -> Result<(String, String), String> {
    let mut all = Sha256::new();
    all.update(format!("trees-pair-{VERSION}\n"));
    for (id, public) in ends {
        all.update(id);
        all.update(b"\n");
        all.update(public);
    }
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, &all.finalize());
    agreement::agree_ephemeral(secret, &UnparsedPublicKey::new(&X25519, their_pub), |shared| {
        let prk = salt.extract(shared);
        let c = expand(&prk, &[b"code"]);
        let n = u64::from_be_bytes(c[..8].try_into().unwrap()) % 1_000_000;
        (format!("{:03} {:03}", n / 1000, n % 1000), hex(&expand(&prk, &[b"key"])))
    })
    .map_err(|_| "bad key from the other computer".to_string())
}

fn expand(prk: &hkdf::Prk, info: &[&[u8]]) -> [u8; 32] {
    let mut out = [0u8; 32];
    prk.expand(info, hkdf::HKDF_SHA256).and_then(|o| o.fill(&mut out)).expect("32 bytes is a fine length");
    out
}

/// A sender's request for a proof: everything that is known before the
/// receiver answers.
#[derive(Clone, Debug)]
struct Ask {
    /// The sender's id.
    from: String,
    /// The receiver's id.
    to: String,
    /// The receiver's address and port, as the sender reached it.
    addr: String,
    /// The sender's nonce.
    nonce: String,
}

/// A request and the receiver's nonce: what a proof and an offer are tied to.
#[derive(Clone, Debug)]
pub struct Exchange {
    ask: Ask,
    reply: String,
}

/// The key for one purpose and one request or exchange (`text`).
fn subkey<L, K>(pair_key: &str, purpose: &str, text: &str, kind: L) -> Option<K>
where
    L: hkdf::KeyType,
    K: for<'a> From<hkdf::Okm<'a, L>>,
{
    let k = unhex(pair_key).filter(|k| k.len() == 32)?;
    let prk = hkdf::Prk::new_less_safe(hkdf::HKDF_SHA256, &k);
    let info = [purpose.as_bytes(), b"\n", text.as_bytes()];
    let okm = prk.expand(&info, kind).ok()?;
    Some(K::from(okm))
}

fn sign(pair_key: &str, purpose: &str, text: &str) -> Option<String> {
    let k: hmac::Key = subkey(pair_key, purpose, text, hmac::HMAC_SHA256)?;
    Some(hex(hmac::sign(&k, text.as_bytes()).as_ref()))
}

fn signed(pair_key: &str, purpose: &str, text: &str, tag: &[u8]) -> bool {
    let k: Option<hmac::Key> = subkey(pair_key, purpose, text, hmac::HMAC_SHA256);
    k.is_some_and(|k| hmac::verify(&k, text.as_bytes(), tag).is_ok())
}

impl Ask {
    fn text(&self) -> String {
        format!("trees-send-{VERSION}\n{}\n{}\n{}\n{}", self.from, self.to, self.addr, self.nonce)
    }
}

impl Exchange {
    fn text(&self) -> String {
        format!("{}\n{}", self.ask.text(), self.reply)
    }

    fn cipher(&self, pair_key: &str) -> Option<LessSafeKey> {
        let k: UnboundKey = subkey(pair_key, OFFER, &self.text(), &CHACHA20_POLY1305)?;
        Some(LessSafeKey::new(k))
    }

    fn seal(&self, pair_key: &str, text: &str) -> Option<String> {
        // The key is this exchange's own; the nonce is fresh all the same.
        let nonce: [u8; aead::NONCE_LEN] = ring::rand::generate(&SystemRandom::new()).ok()?.expose();
        let mut data = text.as_bytes().to_vec();
        self.cipher(pair_key)?.seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::from(self.text()), &mut data).ok()?;
        Some(hex(&nonce) + &hex(&data))
    }

    fn open(&self, pair_key: &str, sealed: &[u8]) -> Option<String> {
        let (nonce, data) = sealed.split_at_checked(aead::NONCE_LEN)?;
        let nonce = aead::Nonce::try_assume_unique_for_key(nonce).ok()?;
        let mut data = data.to_vec();
        let plain = self.cipher(pair_key)?.open_in_place(nonce, aead::Aad::from(self.text()), &mut data).ok()?;
        String::from_utf8(plain.to_vec()).ok()
    }
}

const ASK: &str = "ask";
const PROOF: &str = "proof";
const OFFER: &str = "offer";
const CANCEL: &str = "cancel";

/// What a cancel signs. The key is that one pairing's own, so it can't be
/// used against another.
fn cancel_text(id: &str) -> String {
    format!("trees-pair-{VERSION}\ncancel\n{id}")
}

/// This trees' own id.
fn my_id(hub: &Hub) -> Option<String> {
    hub.peers.lock().ok().map(|p| p.me())
}

/// An id or a nonce in a request: there, and of the right shape. Nothing
/// that isn't gets as far as a key or a signature.
fn token<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args[name].as_str().filter(|s| id_ok(s))
}

/// An address as both sides write it.
fn addr_text(a: SocketAddr) -> String {
    SocketAddr::new(super::unmap(a.ip()), a.port()).to_string()
}

fn clean_name(raw: &str) -> String {
    let n: String = raw.trim().chars().filter(|c| !c.is_control() && !super::is_bidi_control(*c)).take(40).collect();
    if n.is_empty() { "Another computer".into() } else { n }
}

// ---------------------------------------------------------------- server side (B)

type Refusal = (u16, String);

fn bad_request() -> Refusal {
    (400, "bad request".into())
}

fn broken() -> Refusal {
    (500, "something went wrong here".into())
}

const BUSY: &str = "already pairing with another device; try again in a couple of minutes";

fn strike(hub: &Hub, ip: IpAddr) {
    hub.guard().fail(ip, Instant::now());
}

fn same_version(args: &Value) -> Result<(), Refusal> {
    if args["v"].as_u64() == Some(VERSION) { Ok(()) } else { Err((426, "update trees on both computers".into())) }
}

fn code_on_screen(hub: &Hub) -> bool {
    hub.pairing.lock().map_or(true, |s| s.as_ref().is_some_and(|p| !p.expired()))
}

pub fn on_hello(hub: &Hub, args: &Value, ip: IpAddr) -> Result<Value, Refusal> {
    let id = token(args, "id").ok_or_else(bad_request)?;
    let me = my_id(hub).ok_or_else(broken)?;
    if id == me {
        return Err(bad_request());
    }
    same_version(args)?;
    let commit = hex32(&args["commit"]).ok_or_else(bad_request)?;
    let now = Instant::now();
    if hub.guard().pair_quiet(ip, now) {
        return Err((409, "pairing was cancelled on that computer; try again later".into()));
    }
    let mut hellos = hub.hellos.lock().map_err(|_| (500, "busy".to_string()))?;
    // A hello nobody followed up counts against its address.
    hellos.waiting.retain(|h| {
        let keep = now.duration_since(h.created) < HELLO_TTL && strike_key(h.ip) != strike_key(ip);
        if !keep {
            strike(hub, h.ip);
        }
        keep
    });
    if code_on_screen(hub) {
        return Err((409, BUSY.into()));
    }
    hellos.room(ip, now)?;
    let (secret, my_pub) = ephemeral().map_err(|e| (500, e))?;
    let mine = commitment("answer", &me, &my_pub);
    if hellos.waiting.len() >= MAX_HELLOS {
        let old = hellos.waiting.remove(0);
        strike(hub, old.ip);
    }
    hellos.waiting.push(Hello { id: id.to_string(), name: clean_name(args["name"].as_str().unwrap_or("")), ip, created: now, commit, secret, my_pub });
    Ok(json!({"v": VERSION, "id": me, "name": hub.name(), "commit": hex(&mine)}))
}

pub fn on_reveal(hub: &Hub, args: &Value, ip: IpAddr) -> Result<Value, Refusal> {
    let id = token(args, "id").ok_or_else(bad_request)?;
    let their_pub = hex32(&args["pub"]).ok_or_else(bad_request)?;
    let me = my_id(hub).ok_or_else(broken)?;
    let now = Instant::now();
    let mut hellos = hub.hellos.lock().map_err(|_| (500, "busy".to_string()))?;
    let at = hellos.waiting.iter().position(|h| h.id == id && h.ip == ip && now.duration_since(h.created) < HELLO_TTL);
    let h = at.map(|i| hellos.waiting.remove(i)).ok_or((400, "no pairing waiting for that device".to_string()))?;
    if commitment("start", id, &their_pub) != h.commit {
        // Someone changed their key: drop the pairing.
        return Err((400, "the key doesn't match what was promised".into()));
    }
    hellos.room(ip, now)?;
    let mut slot = hub.pairing.lock().map_err(|_| (500, "busy".to_string()))?;
    // A code on the screen is never swapped for another under the person's eyes.
    if slot.as_ref().is_some_and(|p| !p.expired()) {
        return Err((409, BUSY.into()));
    }
    let (code, key) = derive(h.secret, &their_pub, [(id, &their_pub), (&me, &h.my_pub)]).map_err(|e| (400, e))?;
    hellos.codes.push((strike_key(ip), now));
    *slot = Some(Pairing { incoming: true, peer_id: h.id, name: h.name, addr: SocketAddr::new(ip, 0), created: now, code, key });
    drop(slot);
    drop(hellos);
    hub.repaint();
    Ok(json!({"pub": hex(&h.my_pub)}))
}

/// The device that started the pairing on this screen gave it up: only it has
/// the key the cancel is signed with. No strike and no waiting time for it.
pub fn on_cancel(hub: &Hub, args: &Value, ip: IpAddr) -> Result<(), Refusal> {
    let (Some(id), Some(sig)) = (token(args, "id"), hex32(&args["sig"])) else { return Err(bad_request()) };
    let mut slot = hub.pairing.lock().map_err(|_| broken())?;
    let Some(p) = slot.as_ref().filter(|p| p.incoming && p.peer_id == id && p.addr.ip() == ip) else {
        return Ok(()); // answered or timed out in the meantime
    };
    if !signed(&p.key, CANCEL, &cancel_text(id), &sig) {
        return Err(bad_request());
    }
    let name = p.name.clone();
    *slot = None;
    drop(slot);
    hub.note(format!("{name} cancelled the pairing"));
    Ok(())
}

/// A proof given, waiting for its offer.
pub struct Given {
    exchange: Exchange,
    at: Instant,
}

#[derive(Debug, PartialEq)]
pub enum NoProof {
    /// The person here hasn't pressed Pair yet: ask again.
    Pending,
    /// Something is missing or malformed.
    Bad,
    No,
}

/// Answers a paired sender's request for a proof that this trees holds the
/// pair key. `local` is the address and port the request came in on.
pub fn prove(hub: &Hub, args: &Value, ip: IpAddr, local: SocketAddr) -> Result<Value, NoProof> {
    let (Some(from), Some(nonce), Some(sig)) = (token(args, "from"), token(args, "nonce"), hex32(&args["sig"])) else { return Err(NoProof::Bad) };
    // First the pairing, then the peers: `answer` moves one to the other while
    // it holds the pairing.
    if hub.pairing.lock().is_ok_and(|s| s.as_ref().is_some_and(|p| p.incoming && !p.expired() && p.peer_id == from && p.addr.ip() == ip)) {
        return Err(NoProof::Pending);
    }
    let (peer, me) = {
        let peers = hub.peers.lock().map_err(|_| NoProof::No)?;
        (peers.get(from).ok_or(NoProof::No)?, peers.me())
    };
    let ask = Ask { from: peer.id.clone(), to: me, addr: addr_text(local), nonce: nonce.to_string() };
    // Signed for another address or another trees: someone is passing it on.
    if !signed(&peer.key, ASK, &ask.text(), &sig) {
        return Err(NoProof::No);
    }
    let ex = Exchange { ask, reply: super::links::new_token() };
    let proof = sign(&peer.key, PROOF, &ex.text()).ok_or(NoProof::No)?;
    let mut given = hub.given.lock().map_err(|_| NoProof::No)?;
    given.retain(|g| g.at.elapsed() < PROOF_TTL);
    if given.len() >= MAX_PROOFS {
        given.remove(0);
    }
    let reply = ex.reply.clone();
    given.push(Given { exchange: ex, at: Instant::now() });
    Ok(json!({"nonce": reply, "proof": proof}))
}

/// Opens an offer sent after a proof. Each proof is good for one offer.
pub fn open_offer(hub: &Hub, args: &Value) -> Result<(Peer, Value), Refusal> {
    let no = |why: &str| (401, why.to_string());
    let (Some(reply), Some(sealed)) = (token(args, "nonce"), args["sealed"].as_str().and_then(unhex).filter(|s| s.len() > SEALED_MIN)) else { return Err(bad_request()) };
    let mut given = hub.given.lock().map_err(|_| broken())?;
    let at = given.iter().position(|g| g.exchange.reply == reply && g.at.elapsed() < PROOF_TTL).ok_or_else(|| no("no proof was given for this offer"))?;
    let ex = &given[at].exchange;
    let peer = hub.peers.lock().ok().and_then(|p| p.get(&ex.ask.from)).ok_or_else(|| no("not paired"))?;
    // A bad one leaves the proof for the real offer.
    let text = ex.open(&peer.key, &sealed).ok_or_else(|| no("bad offer"))?;
    given.remove(at);
    let offer: Value = serde_json::from_str(&text).ok().filter(Value::is_object).ok_or_else(|| no("bad offer"))?;
    Ok((peer, offer))
}

// ---------------------------------------------------------------- client side (A)

fn agent() -> ureq::Agent {
    // No redirects: only the device itself is ever talked to.
    ureq::AgentBuilder::new().redirects(0).timeout_connect(Duration::from_secs(6)).timeout(Duration::from_secs(10)).build()
}

/// POSTs `body`; the reply's status and JSON (null if it isn't any).
fn post(addr: SocketAddr, path: &str, body: &Value) -> Result<(u16, Value), String> {
    let r = match agent().post(&format!("http://{addr}{path}")).set("Content-Type", "application/json").send_string(&body.to_string()) {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => return Err(format!("it didn't answer: {e}")),
    };
    let status = r.status();
    Ok((status, r.into_string().ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)))
}

fn pair_step(addr: SocketAddr, path: &str, body: &Value) -> Result<Value, String> {
    match post(addr, path, body)? {
        (200, v) => Ok(v),
        // An older trees has no such route (401 or 404), or says so itself.
        (401 | 404 | 426, _) => Err(UPDATE.into()),
        (409, _) => Err("it's busy pairing, or pairing was just cancelled there; try again in a few minutes".into()),
        (429, _) => Err("it's refusing for a while after too many tries; try again in ten minutes".into()),
        (c, _) => Err(format!("it answered {c}")),
    }
}

/// Starts pairing with the device at `addr` whose announced id is
/// `peer_id`. On success both screens show the same code; the pairing is
/// done once the person presses Pair here (`answer`) and there.
pub fn start_outgoing(hub: &Hub, addr: SocketAddr, peer_id: &str, name: &str) -> Result<(), String> {
    const OTHER: &str = "finish the other pairing first";
    if code_on_screen(hub) {
        return Err(OTHER.into());
    }
    let me = my_id(hub).ok_or("busy")?;
    let (secret, my_pub) = ephemeral()?;
    let hello = pair_step(addr, "/api/pair/hello", &json!({"v": VERSION, "id": me, "name": hub.name(), "commit": hex(&commitment("start", &me, &my_pub))}))?;
    if hello["v"].as_u64() != Some(VERSION) {
        return Err(UPDATE.into());
    }
    if hello["id"].as_str() != Some(peer_id) || peer_id == me {
        return Err("it isn't the device that was announced".into());
    }
    let promised = hex32(&hello["commit"]).ok_or("it sent a bad answer")?;
    let reveal = pair_step(addr, "/api/pair/reveal", &json!({"id": me, "pub": hex(&my_pub)}))?;
    let their_pub = hex32(&reveal["pub"]).ok_or("it sent a bad key")?;
    if commitment("answer", peer_id, &their_pub) != promised {
        return Err("its key isn't the one it promised; another device may be in between".into());
    }
    let (code, key) = derive(secret, &their_pub, [(&me, &my_pub), (peer_id, &their_pub)])?;
    let mut slot = hub.pairing.lock().map_err(|_| "busy")?;
    if slot.as_ref().is_some_and(|p| !p.expired()) {
        return Err(OTHER.into());
    }
    *slot = Some(Pairing { incoming: false, peer_id: peer_id.to_string(), name: name.to_string(), addr, created: Instant::now(), code, key });
    drop(slot);
    hub.repaint();
    Ok(())
}

/// Waits (up to the pairing's lifetime) for the person here to answer.
/// True if they pressed Pair.
pub fn wait_for_answer(hub: &Hub, peer_id: &str) -> bool {
    let until = Instant::now() + PAIR_TTL + Duration::from_secs(1);
    while Instant::now() < until {
        if hub.peers.lock().is_ok_and(|p| p.get(peer_id).is_some()) {
            return true;
        }
        let waiting = hub.pairing.lock().is_ok_and(|s| s.as_ref().is_some_and(|p| p.peer_id == peer_id && !p.expired()));
        if !waiting {
            return hub.peers.lock().is_ok_and(|p| p.get(peer_id).is_some());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

#[derive(Debug, PartialEq)]
pub enum ProveError {
    /// The other person hasn't pressed Pair yet.
    Pending,
    /// The other side doesn't know us.
    NotPaired,
    Failed(String),
}

/// Asks the device at `addr` to prove it is `peer`. The exchange returned is
/// what the offer is then sealed with.
pub fn challenge(hub: &Hub, addr: SocketAddr, peer: &Peer) -> Result<Exchange, ProveError> {
    let fail = |e: &str| ProveError::Failed(e.into());
    let me = my_id(hub).ok_or_else(|| fail("busy"))?;
    let ask = Ask { from: me, to: peer.id.clone(), addr: addr_text(addr), nonce: super::links::new_token() };
    let sig = sign(&peer.key, ASK, &ask.text()).ok_or_else(|| fail("bad pair key"))?;
    let v = match post(addr, "/api/peer/prove", &json!({"v": VERSION, "from": ask.from, "nonce": ask.nonce, "sig": sig})).map_err(ProveError::Failed)? {
        (200, v) => v,
        (401, _) => return Err(ProveError::NotPaired),
        (409, _) => return Err(ProveError::Pending),
        (426, _) => return Err(fail(UPDATE)),
        (429, _) => return Err(fail("it's refusing for a while after wrong tries")),
        (c, _) => return Err(ProveError::Failed(format!("it answered {c}"))),
    };
    const UNPROVEN: &str = "it couldn't prove it's the device you paired with";
    let (Some(reply), Some(proof)) = (token(&v, "nonce"), hex32(&v["proof"])) else { return Err(fail(UNPROVEN)) };
    let ex = Exchange { ask, reply: reply.to_string() };
    if !signed(&peer.key, PROOF, &ex.text(), &proof) {
        return Err(fail(UNPROVEN));
    }
    Ok(ex)
}

/// The offer as it goes over the network.
pub fn seal_offer(peer: &Peer, ex: &Exchange, offer: &Value) -> Option<Value> {
    Some(json!({"v": VERSION, "nonce": ex.reply, "sealed": ex.seal(&peer.key, &offer.to_string())?}))
}

/// Posts a sealed offer to a device that has just proved itself.
pub fn post_offer(addr: SocketAddr, sealed: &Value) -> Result<(), String> {
    match post(addr, "/api/offer", sealed)?.0 {
        200 => Ok(()),
        401 => Err("it refused the offer; try again".into()),
        426 => Err(UPDATE.into()),
        429 => Err("it has too many offers waiting, or is refusing for a while after wrong tries; try again later".into()),
        c => Err(format!("it answered {c}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share::{links, MAX_FAILS};

    fn hub(name: &str) -> Hub {
        Hub::new(links::LinkStore::default(), PathBuf::from("."), "TESTKEY234", name)
    }

    fn ip(n: u32) -> IpAddr {
        IpAddr::V4(std::net::Ipv4Addr::from(0xc0a8_0100 + n))
    }

    /// A device talking to `on_hello`/`on_reveal` by hand.
    struct Dev {
        id: String,
        public: Vec<u8>,
        secret: EphemeralPrivateKey,
    }

    impl Dev {
        fn new() -> Dev {
            let (secret, public) = ephemeral().unwrap();
            Dev { id: new_id(), public, secret }
        }

        fn hello(&self, b: &Hub, ip: IpAddr) -> Result<Value, Refusal> {
            on_hello(b, &json!({"v": VERSION, "id": self.id, "name": "Dev", "commit": hex(&commitment("start", &self.id, &self.public))}), ip)
        }

        fn reveal(&self, b: &Hub, ip: IpAddr) -> Result<Value, Refusal> {
            on_reveal(b, &json!({"id": self.id, "pub": hex(&self.public)}), ip)
        }
    }

    #[test]
    fn the_answering_side_promises_its_key_and_shows_it_only_after_the_reveal() {
        let b = hub("B");
        let me = b.peers.lock().unwrap().me();
        let d = Dev::new();
        let hello = d.hello(&b, ip(1)).unwrap();
        assert!(hello.get("pub").is_none(), "{hello}");
        assert!(view(&b).is_none(), "nothing on the screen yet");
        let r = d.reveal(&b, ip(1)).unwrap();
        let their = hex32(&r["pub"]).unwrap();
        assert_eq!(hex32(&hello["commit"]).unwrap(), commitment("answer", &me, &their));
        let (code, _) = derive(d.secret, &their, [(&d.id, &d.public), (&me, &their)]).unwrap();
        assert_eq!(view(&b).unwrap().code, code);
        // The roles aren't interchangeable.
        assert_ne!(commitment("answer", &me, &their), commitment("start", &me, &their));
    }

    #[test]
    fn abandoned_hellos_lock_an_address_out() {
        let b = hub("B");
        for _ in 0..=MAX_FAILS {
            assert!(!b.guard().blocked(ip(1), Instant::now()));
            Dev::new().hello(&b, ip(1)).unwrap();
        }
        assert!(b.guard().blocked(ip(1), Instant::now()));
        assert_eq!(b.hellos.lock().unwrap().waiting.len(), 1, "one waiting per address");
    }

    #[test]
    fn hellos_from_many_addresses_stay_few_and_never_keep_a_real_one_out() {
        let b = hub("B");
        for i in 0..200 {
            Dev::new().hello(&b, ip(i)).unwrap();
            assert!(b.hellos.lock().unwrap().waiting.len() <= MAX_HELLOS);
        }
        assert!(view(&b).is_none());
        let real = Dev::new();
        real.hello(&b, ip(250)).unwrap();
        for i in 0..MAX_HELLOS as u32 - 1 {
            Dev::new().hello(&b, ip(i)).unwrap();
        }
        real.reveal(&b, ip(250)).unwrap();
        assert_eq!(view(&b).unwrap().peer_id, real.id);
    }

    #[test]
    fn the_limits_are_the_decided_ones() {
        let secs = Duration::from_secs;
        assert_eq!((PAIR_TTL, HELLO_TTL, PROOF_TTL), (secs(120), secs(10), secs(60)));
        assert_eq!((MAX_HELLOS, MAX_CODES, MAX_CODES_PER_ADDR, MAX_PROOFS), (8, 12, 4, 32));
    }

    fn ago(s: u64) -> Instant {
        Instant::now().checked_sub(Duration::from_secs(s)).expect("the computer has been on for minutes")
    }

    #[test]
    fn a_hello_and_a_code_run_out() {
        for (s, good) in [(5, true), (10, false)] {
            let (b, d) = (hub("B"), Dev::new());
            d.hello(&b, ip(1)).unwrap();
            b.hellos.lock().unwrap().waiting[0].created = ago(s);
            assert_eq!(d.reveal(&b, ip(1)).is_ok(), good, "a hello from {s} s ago");
        }
        for (s, good) in [(110, true), (121, false)] {
            let (b, d) = (hub("B"), Dev::new());
            d.hello(&b, ip(1)).unwrap();
            d.reveal(&b, ip(1)).unwrap();
            let seen = view(&b).unwrap();
            b.pairing.lock().unwrap().as_mut().unwrap().created = ago(s);
            // Pressed just after it ran out, with the code still drawn.
            answer(&b, &seen, true);
            assert_eq!(b.peers.lock().unwrap().list().len(), good as usize, "a code from {s} s ago");
        }
    }

    #[test]
    fn a_cancelled_pairing_keeps_that_address_quiet() {
        let (b, d) = (hub("B"), Dev::new());
        d.hello(&b, ip(1)).unwrap();
        d.reveal(&b, ip(1)).unwrap();
        answer(&b, &view(&b).unwrap(), false);
        assert_eq!(Dev::new().hello(&b, ip(1)).unwrap_err().0, 409);
        assert!(Dev::new().hello(&b, ip(2)).is_ok());
        // Still after a panic in the middle of it.
        b.panic_in_guard();
        assert_eq!(Dev::new().hello(&b, ip(1)).unwrap_err().0, 409);
        assert!(Dev::new().hello(&b, ip(3)).is_ok());
        // And when the panic came before the cancelling.
        let (b, d) = (hub("B"), Dev::new());
        d.hello(&b, ip(1)).unwrap();
        d.reveal(&b, ip(1)).unwrap();
        b.panic_in_guard();
        answer(&b, &view(&b).unwrap(), false);
        assert_eq!(Dev::new().hello(&b, ip(1)).unwrap_err().0, 409);
    }

    #[test]
    fn lockouts_hold_and_count_after_a_panic() {
        let b = hub("B");
        let now = Instant::now();
        let locked = |n| b.guard().blocked(ip(n), now);
        for _ in 0..MAX_FAILS {
            strike(&b, ip(1));
        }
        b.panic_in_guard();
        assert!(locked(1) && !locked(2));
        for _ in 0..MAX_FAILS {
            strike(&b, ip(2));
        }
        assert!(locked(2));
    }

    /// Lets the code on the screen run out.
    fn run_out(b: &Hub) {
        b.pairing.lock().unwrap().take().expect("a code was shown");
    }

    #[test]
    fn codes_are_few_per_address_and_in_total() {
        let b = hub("B");
        let mut shown = 0;
        let mut addr = 0;
        while shown < MAX_CODES {
            for _ in 0..MAX_CODES_PER_ADDR {
                let d = Dev::new();
                d.hello(&b, ip(addr)).unwrap();
                d.reveal(&b, ip(addr)).unwrap();
                run_out(&b);
                shown += 1;
            }
            assert_eq!(Dev::new().hello(&b, ip(addr)).unwrap_err().0, 429, "that address had its share");
            addr += 1;
        }
        for i in 0..50 {
            assert_eq!(Dev::new().hello(&b, ip(100 + i)).unwrap_err().0, 429, "and so did all of them together");
        }
        // Nobody new is locked out for it, and it passes with the window.
        assert!(!b.guard().blocked(ip(100), Instant::now()));
        let later = Instant::now() + WINDOW;
        assert!(b.hellos.lock().unwrap().room(ip(100), later).is_ok());
    }

    #[test]
    fn a_code_on_the_screen_is_never_swapped() {
        let b = hub("B");
        let d = Dev::new();
        let late = Dev::new();
        late.hello(&b, ip(2)).unwrap();
        d.hello(&b, ip(1)).unwrap();
        d.reveal(&b, ip(1)).unwrap();
        let seen = view(&b).unwrap();
        // Not by the same device, nor by a hello from before.
        assert_eq!(d.hello(&b, ip(1)).unwrap_err().0, 409);
        assert_eq!(late.reveal(&b, ip(2)).unwrap_err().0, 409);
        assert_eq!(view(&b).unwrap(), seen);
        // An answer to another code does nothing.
        answer(&b, &PairView { code: "000 00x".into(), ..seen.clone() }, true);
        assert!(b.peers.lock().unwrap().list().is_empty());
        answer(&b, &seen, true);
        assert_eq!(b.peers.lock().unwrap().list().len(), 1);
    }

    #[test]
    fn another_version_is_told_to_update() {
        let b = hub("B");
        let r = on_hello(&b, &json!({"id": new_id(), "name": "Old", "commit": hex(&[1u8; 32])}), ip(1));
        assert_eq!(r.unwrap_err().0, 426);
    }

    /// Two hubs that are paired, and each one's entry for the other.
    fn paired() -> (Hub, Hub, Peer) {
        let (a, b) = (hub("A"), hub("B"));
        let (ia, ib) = (a.peers.lock().unwrap().me(), b.peers.lock().unwrap().me());
        let key = new_id() + &new_id();
        let to_b = Peer { id: ib, name: "B".into(), key: key.clone() };
        a.peers.lock().unwrap().add(to_b.clone());
        b.peers.lock().unwrap().add(Peer { id: ia, name: "A".into(), key });
        (a, b, to_b)
    }

    fn ask(a: &Hub, to: &Peer, addr: SocketAddr) -> (Ask, Value) {
        let ask = Ask { from: my_id(a).unwrap(), to: to.id.clone(), addr: addr_text(addr), nonce: links::new_token() };
        let v = json!({"v": VERSION, "from": ask.from, "nonce": ask.nonce, "sig": sign(&to.key, ASK, &ask.text()).unwrap()});
        (ask, v)
    }

    /// `v` with each of `fields` missing, empty, null, or of the wrong length.
    fn spoiled(v: &Value, fields: &[&str]) -> Vec<Value> {
        let mut out = Vec::new();
        for f in fields {
            let mut gone = v.clone();
            gone.as_object_mut().unwrap().remove(*f);
            out.push(gone);
            for bad in [json!(""), json!(null), json!(5), json!("abcd"), json!("zz".repeat(32)), json!("a".repeat(33))] {
                let mut w = v.clone();
                w[*f] = bad;
                out.push(w);
            }
        }
        out
    }

    #[test]
    fn missing_or_malformed_fields_are_refused_before_any_crypto() {
        let (a, b, peer) = paired();
        let here: SocketAddr = "192.168.1.7:47640".parse().unwrap();
        let (_, req) = ask(&a, &peer, here);
        for bad in spoiled(&req, &["from", "nonce", "sig"]) {
            assert_eq!(prove(&b, &bad, ip(1), here), Err(NoProof::Bad), "{bad}");
        }
        assert!(b.given.lock().unwrap().is_empty());
        let (ask, req) = ask(&a, &peer, here);
        let reply = prove(&b, &req, ip(1), here).unwrap()["nonce"].as_str().unwrap().to_string();
        let sealed = seal_offer(&peer, &Exchange { ask, reply }, &json!({"name": "a"})).unwrap();
        for bad in spoiled(&sealed, &["nonce", "sealed"]) {
            let code = open_offer(&b, &bad).unwrap_err().0;
            assert_eq!(code, 400, "{bad}");
        }
        open_offer(&b, &sealed).unwrap();
        let hello = json!({"v": VERSION, "id": new_id(), "commit": new_id() + &new_id()});
        for bad in spoiled(&hello, &["id", "commit"]) {
            assert_eq!(on_hello(&b, &bad, ip(1)).unwrap_err().0, 400, "{bad}");
        }
        let reveal = json!({"id": new_id(), "pub": new_id() + &new_id()});
        for bad in spoiled(&reveal, &["id", "pub"]) {
            assert_eq!(on_reveal(&b, &bad, ip(1)).unwrap_err().0, 400, "{bad}");
        }
    }

    #[test]
    fn a_proof_is_only_for_the_address_the_sender_reached() {
        let (a, b, peer) = paired();
        let here: SocketAddr = "192.168.1.7:47640".parse().unwrap();
        let (first, req) = ask(&a, &peer, here);
        // Passed on from another address, or another port of the same one.
        for other in ["192.168.1.66:47640", "192.168.1.7:47641"] {
            let (_, req) = ask(&a, &peer, other.parse().unwrap());
            assert_eq!(prove(&b, &req, ip(66), here), Err(NoProof::No), "{other}");
        }
        // Signed by nobody, or from someone unknown.
        assert_eq!(prove(&b, &json!({"from": first.from, "nonce": first.nonce, "sig": new_id() + &new_id()}), ip(1), here), Err(NoProof::No));
        assert_eq!(prove(&b, &json!({"from": new_id(), "nonce": first.nonce, "sig": req["sig"]}), ip(1), here), Err(NoProof::No));
        assert!(b.given.lock().unwrap().is_empty());
        // The real thing; the request's signature isn't a proof.
        let v = prove(&b, &req, ip(1), here).unwrap();
        let ex = Exchange { ask: first, reply: v["nonce"].as_str().unwrap().into() };
        let (proof, sig) = (hex32(&v["proof"]).unwrap(), hex32(&req["sig"]).unwrap());
        assert!(signed(&peer.key, PROOF, &ex.text(), &proof));
        assert!(!signed(&peer.key, PROOF, &ex.text(), &sig) && !signed(&peer.key, ASK, &ex.ask.text(), &proof));
    }

    #[test]
    fn an_offer_is_sealed_and_taken_once() {
        let (a, b, peer) = paired();
        let here: SocketAddr = "192.168.1.7:47640".parse().unwrap();
        let start = || {
            let (ask, req) = ask(&a, &peer, here);
            Exchange { ask, reply: prove(&b, &req, ip(1), here).unwrap()["nonce"].as_str().unwrap().into() }
        };
        let ex = start();
        let offer = json!({"name": "secret plan.txt", "url": "http://192.168.1.2:47640/s/0123456789abcdef0123456789abcdef/file"});
        let sealed = seal_offer(&peer, &ex, &offer).unwrap();
        assert!(!sealed.to_string().contains("secret") && !sealed.to_string().contains("0123456789abcdef0123"));
        // Changed on the way, or meant for another exchange: refused, and the
        // real one still gets in.
        let mut bent = sealed.clone();
        let s = sealed["sealed"].as_str().unwrap();
        bent["sealed"] = json!(format!("{}{}", &s[..s.len() - 1], if s.ends_with('0') { "1" } else { "0" }));
        assert!(open_offer(&b, &bent).is_err());
        let other = start();
        let mut moved = sealed.clone();
        moved["nonce"] = json!(other.reply);
        assert!(open_offer(&b, &moved).is_err());
        for junk in ["", "00", "zz", "\u{e9}\u{e9}"] {
            assert!(open_offer(&b, &json!({"nonce": ex.reply, "sealed": junk})).is_err());
        }
        let (from, got) = open_offer(&b, &sealed).unwrap();
        assert_eq!((from.name.as_str(), got), ("A", offer));
        assert!(open_offer(&b, &sealed).is_err(), "replay");
        // Sealed properly but not an offer at all.
        let sealed = seal_offer(&peer, &start(), &json!(["x"])).unwrap();
        assert!(open_offer(&b, &sealed).is_err());
        // Too late.
        let ex = start();
        let sealed = seal_offer(&peer, &ex, &json!({})).unwrap();
        if let Some(old) = Instant::now().checked_sub(PROOF_TTL) {
            b.given.lock().unwrap().iter_mut().for_each(|g| g.at = old);
            assert!(open_offer(&b, &sealed).is_err());
        }
    }

    #[test]
    fn proofs_waiting_stay_bounded() {
        let (a, b, peer) = paired();
        let here: SocketAddr = "192.168.1.7:47640".parse().unwrap();
        let (_, req) = ask(&a, &peer, here);
        for _ in 0..MAX_PROOFS * 3 {
            prove(&b, &req, ip(1), here).unwrap();
        }
        assert_eq!(b.given.lock().unwrap().len(), MAX_PROOFS);
    }
}
