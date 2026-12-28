//! Pairing with another trees, so "Send to" never hands out the home key.
//!
//! Devices found over mDNS are not trusted: anyone on the Wi-Fi can announce
//! `_trees._tcp` under any name. So the first Send to a device pairs with it
//! once:
//! 1. this trees (A) posts `hello` with its id and a commitment
//!    `SHA-256(A_pub)` to a fresh X25519 key; the other trees (B) answers
//!    with its id and its own fresh public key `B_pub`;
//! 2. A posts `reveal` with `A_pub`; B checks it against the commitment;
//! 3. both work out the shared secret and show the same six-digit code. The
//!    person checks the codes match and presses Pair on both screens; each
//!    side then keeps a key for the other (`share_peers.json`).
//!
//! The commitment makes a man in the middle commit to its keys before it can
//! see the other side's, so it can't steer both codes to match (one in a
//! million per try, and every bad try counts toward the lockout).
//!
//! After that, sending is: A asks B to prove it holds the pair key
//! (`HMAC(key, nonce)`), then posts the offer signed with the same key, the
//! time and that nonce. The key itself never goes over the network.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::Hub;

pub const PEER_HEADER: &str = "X-Trees-Peer";
pub const TIME_HEADER: &str = "X-Trees-Time";
pub const NONCE_HEADER: &str = "X-Trees-Nonce";
pub const SIG_HEADER: &str = "X-Trees-Sig";

/// How long a pairing waits for both people to press Pair.
pub const PAIR_TTL: Duration = Duration::from_secs(120);
/// How far a signed offer's clock may be off.
pub const MAX_SKEW_SECS: u64 = 300;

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

enum Stage {
    /// B: waiting for A's reveal.
    WaitReveal { commit: Vec<u8>, secret: EphemeralPrivateKey, my_pub: Vec<u8> },
    /// Both: waiting for the person to compare codes.
    Confirm { code: String, key: String },
}

pub struct Pairing {
    /// Started by the other device.
    pub incoming: bool,
    pub peer_id: String,
    pub name: String,
    ip: IpAddr,
    created: Instant,
    stage: Stage,
}

impl Pairing {
    fn expired(&self) -> bool {
        self.created.elapsed() > PAIR_TTL
    }
}

/// What the app shows while a pairing waits for the person.
#[derive(Clone, Debug, PartialEq)]
pub struct PairView {
    pub incoming: bool,
    pub peer_id: String,
    pub name: String,
    pub code: String,
}

pub fn view(hub: &Hub) -> Option<PairView> {
    let mut slot = hub.pairing.lock().ok()?;
    if slot.as_ref().is_some_and(|p| p.expired()) {
        *slot = None;
    }
    let p = slot.as_ref()?;
    match &p.stage {
        Stage::Confirm { code, .. } => Some(PairView { incoming: p.incoming, peer_id: p.peer_id.clone(), name: p.name.clone(), code: code.clone() }),
        Stage::WaitReveal { .. } => None,
    }
}

/// The person pressed Pair (or Cancel) after comparing the codes.
pub fn answer(hub: &Hub, peer_id: &str, accept: bool) {
    let Ok(mut slot) = hub.pairing.lock() else { return };
    if slot.as_ref().is_none_or(|p| p.peer_id != peer_id) {
        return;
    }
    let p = slot.take().unwrap();
    if !accept && p.incoming {
        if let Ok(mut g) = hub.guard.lock() {
            g.pair_declined(p.ip, Instant::now());
        }
    }
    if let (true, false, Stage::Confirm { key, .. }) = (accept, p.expired(), p.stage) {
        if let Ok(mut peers) = hub.peers.lock() {
            peers.add(Peer { id: p.peer_id, name: p.name, key });
        }
    }
    drop(slot);
    hub.repaint();
}

// ---------------------------------------------------------------- crypto bits

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || s.len() > 256 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn ephemeral() -> Result<(EphemeralPrivateKey, Vec<u8>), String> {
    let rng = ring::rand::SystemRandom::new();
    let secret = EphemeralPrivateKey::generate(&X25519, &rng).map_err(|_| "no random numbers".to_string())?;
    let public = secret.compute_public_key().map_err(|_| "no key".to_string())?.as_ref().to_vec();
    Ok((secret, public))
}

/// The code both screens show and the key both sides keep, from the shared
/// secret and both public keys (initiator's first).
fn derive(secret: EphemeralPrivateKey, their_pub: &[u8], init_pub: &[u8], resp_pub: &[u8]) -> Result<(String, String), String> {
    agreement::agree_ephemeral(secret, &UnparsedPublicKey::new(&X25519, their_pub), |shared| {
        let mut code = Sha256::new();
        code.update(b"trees-pair-code\n");
        code.update(init_pub);
        code.update(resp_pub);
        code.update(shared);
        let c = code.finalize();
        let n = u32::from_be_bytes([c[0], c[1], c[2], c[3]]) % 1_000_000;
        let mut key = Sha256::new();
        key.update(b"trees-pair-key\n");
        key.update(init_pub);
        key.update(resp_pub);
        key.update(shared);
        (format!("{:03} {:03}", n / 1000, n % 1000), hex(&key.finalize()))
    })
    .map_err(|_| "bad key from the other computer".to_string())
}

fn mac(key_hex: &str, msg: &str) -> Option<hmac::Tag> {
    let k = unhex(key_hex)?;
    Some(hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &k), msg.as_bytes()))
}

fn mac_ok(key_hex: &str, msg: &str, tag_hex: &str) -> bool {
    let (Some(k), Some(tag)) = (unhex(key_hex), unhex(tag_hex)) else { return false };
    hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, &k), msg.as_bytes(), &tag).is_ok()
}

fn prove_msg(nonce: &str, prover: &str) -> String {
    format!("trees-prove\n{nonce}\n{prover}")
}

fn offer_msg(time: &str, nonce: &str, body: &str) -> String {
    format!("trees-offer\n{time}\n{nonce}\n{body}")
}

fn clean_name(raw: &str) -> String {
    let n: String = raw.trim().chars().filter(|c| !c.is_control() && !super::is_bidi_control(*c)).take(40).collect();
    if n.is_empty() { "Another computer".into() } else { n }
}

// ---------------------------------------------------------------- server side (B)

type Refusal = (u16, String);

pub fn on_hello(hub: &Hub, args: &Value, ip: IpAddr) -> Result<Value, Refusal> {
    let id = args["id"].as_str().unwrap_or("");
    let commit = args["commit"].as_str().and_then(unhex).filter(|c| c.len() == 32).ok_or((400, "bad pairing request".to_string()))?;
    let me = hub.peers.lock().map(|p| p.me()).unwrap_or_default();
    if !id_ok(id) || id == me {
        return Err((400, "bad pairing request".into()));
    }
    if hub.guard.lock().is_ok_and(|g| g.pair_quiet(ip, Instant::now())) {
        return Err((409, "pairing was cancelled on that computer; try again later".into()));
    }
    let mut slot = hub.pairing.lock().map_err(|_| (500, "busy".to_string()))?;
    if slot.as_ref().is_some_and(|p| !p.expired() && !(p.incoming && p.peer_id == id && p.ip == ip)) {
        return Err((409, "already pairing with another device; try again in a couple of minutes".into()));
    }
    let (secret, my_pub) = ephemeral().map_err(|e| (500, e))?;
    *slot = Some(Pairing {
        incoming: true,
        peer_id: id.to_string(),
        name: clean_name(args["name"].as_str().unwrap_or("")),
        ip,
        created: Instant::now(),
        stage: Stage::WaitReveal { commit, secret, my_pub: my_pub.clone() },
    });
    Ok(json!({"id": me, "name": hub.name(), "pub": hex(&my_pub)}))
}

pub fn on_reveal(hub: &Hub, args: &Value, ip: IpAddr) -> Result<Value, Refusal> {
    let id = args["id"].as_str().unwrap_or("");
    let their_pub = args["pub"].as_str().and_then(unhex).filter(|p| p.len() == 32).ok_or((400, "bad pairing request".to_string()))?;
    let mut slot = hub.pairing.lock().map_err(|_| (500, "busy".to_string()))?;
    let ours = slot.as_ref().is_some_and(|p| p.incoming && p.peer_id == id && p.ip == ip && !p.expired() && matches!(p.stage, Stage::WaitReveal { .. }));
    if !ours {
        return Err((409, "no pairing waiting for that device".into()));
    }
    let mut p = slot.take().unwrap();
    let Stage::WaitReveal { commit, secret, my_pub } = p.stage else { unreachable!() };
    if Sha256::digest(&their_pub).as_slice() != commit.as_slice() {
        // Someone changed their key after seeing ours: drop the pairing.
        return Err((400, "the key doesn't match what was promised".into()));
    }
    let (code, key) = derive(secret, &their_pub, &their_pub, &my_pub).map_err(|e| (400, e))?;
    p.stage = Stage::Confirm { code, key };
    *slot = Some(p);
    drop(slot);
    hub.repaint();
    Ok(json!({"ok": true}))
}

/// Answer a paired device's challenge: proof that this trees holds the pair key.
pub fn prove(hub: &Hub, from: &str, nonce: &str) -> Option<Value> {
    if !id_ok(nonce) {
        return None;
    }
    let peers = hub.peers.lock().ok()?;
    let peer = peers.get(from)?;
    let me = peers.me();
    let tag = mac(&peer.key, &prove_msg(nonce, &me))?;
    Some(json!({"id": me, "proof": hex(tag.as_ref())}))
}

/// Checks a signed offer: a paired device, a fresh time, an unused nonce and
/// a good signature over all of it.
pub fn check_signed(hub: &Hub, peer_id: &str, time: &str, nonce: &str, sig: &str, body: &str) -> Result<Peer, String> {
    let peer = hub.peers.lock().ok().and_then(|p| p.get(peer_id)).ok_or("not paired")?;
    let t: u64 = time.parse().map_err(|_| "bad time")?;
    if t.abs_diff(super::links::now_secs()) > MAX_SKEW_SECS {
        return Err("the clocks are too far apart".into());
    }
    if !id_ok(nonce) {
        return Err("bad nonce".into());
    }
    if !mac_ok(&peer.key, &offer_msg(time, nonce, body), sig) {
        return Err("bad signature".into());
    }
    let mut seen = hub.seen_nonces.lock().map_err(|_| "busy")?;
    if seen.iter().any(|n| n == nonce) {
        return Err("already used".into());
    }
    seen.push_back(nonce.to_string());
    while seen.len() > 512 {
        seen.pop_front();
    }
    Ok(peer)
}

pub type Seen = VecDeque<String>;

// ---------------------------------------------------------------- client side (A)

fn agent() -> ureq::Agent {
    // No redirects: only the device itself is ever talked to.
    ureq::AgentBuilder::new().redirects(0).timeout_connect(Duration::from_secs(6)).timeout(Duration::from_secs(10)).build()
}

fn post_json(addr: SocketAddr, path: &str, body: &Value) -> Result<Value, String> {
    let r = agent().post(&format!("http://{addr}{path}")).set("Content-Type", "application/json").send_string(&body.to_string());
    match r {
        Ok(r) => r.into_string().ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).ok_or_else(|| "it sent a bad answer".to_string()),
        Err(ureq::Error::Status(409, _)) => Err("it's busy pairing with another device; try again in a couple of minutes".into()),
        Err(ureq::Error::Status(429, _)) => Err("it's refusing for a while after wrong tries".into()),
        Err(ureq::Error::Status(c, _)) => Err(format!("it answered {c} (an older trees? update it)")),
        Err(e) => Err(format!("it didn't answer: {e}")),
    }
}

/// Starts pairing with the device at `addr` whose announced id is
/// `peer_id`. On success both screens show the same code; the pairing is
/// done once the person presses Pair here (`answer`) and there.
pub fn start_outgoing(hub: &Hub, addr: SocketAddr, peer_id: &str, name: &str) -> Result<(), String> {
    {
        let slot = hub.pairing.lock().map_err(|_| "busy")?;
        if slot.as_ref().is_some_and(|p| !p.expired()) {
            return Err("finish the other pairing first".into());
        }
    }
    let me = hub.peers.lock().map(|p| p.me()).unwrap_or_default();
    let (secret, my_pub) = ephemeral()?;
    let hello = post_json(addr, "/api/pair/hello", &json!({"id": me, "name": hub.name(), "commit": hex(&Sha256::digest(&my_pub))}))?;
    if hello["id"].as_str() != Some(peer_id) {
        return Err("it isn't the device that was announced".into());
    }
    let their_pub = hello["pub"].as_str().and_then(unhex).filter(|p| p.len() == 32).ok_or("it sent a bad key")?;
    post_json(addr, "/api/pair/reveal", &json!({"id": me, "pub": hex(&my_pub)}))?;
    let (code, key) = derive(secret, &their_pub, &my_pub, &their_pub)?;
    let mut slot = hub.pairing.lock().map_err(|_| "busy")?;
    *slot = Some(Pairing { incoming: false, peer_id: peer_id.to_string(), name: name.to_string(), ip: addr.ip(), created: Instant::now(), stage: Stage::Confirm { code, key } });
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
    /// The other side doesn't know us (yet: its person may not have pressed Pair).
    NotPaired,
    Failed(String),
}

/// Asks the device at `addr` to prove it is `peer`. Returns the nonce, which
/// the signed offer then uses.
pub fn challenge(hub: &Hub, addr: SocketAddr, peer: &Peer) -> Result<String, ProveError> {
    let me = hub.peers.lock().map(|p| p.me()).unwrap_or_default();
    let nonce = super::links::new_token();
    let r = agent().get(&format!("http://{addr}/api/peer/prove?from={me}&nonce={nonce}")).call();
    let v: Value = match r {
        Ok(r) => r.into_string().ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).ok_or_else(|| ProveError::Failed("it sent a bad answer".into()))?,
        Err(ureq::Error::Status(401, _)) => return Err(ProveError::NotPaired),
        Err(ureq::Error::Status(429, _)) => return Err(ProveError::Failed("it's refusing for a while after wrong tries".into())),
        Err(e) => return Err(ProveError::Failed(format!("it didn't answer: {e}"))),
    };
    let ok = v["id"].as_str() == Some(peer.id.as_str()) && mac_ok(&peer.key, &prove_msg(&nonce, &peer.id), v["proof"].as_str().unwrap_or(""));
    if !ok {
        return Err(ProveError::Failed("it couldn't prove it's the device you paired with".into()));
    }
    Ok(nonce)
}

/// Posts a signed offer to a device that has just proved itself.
pub fn post_offer(hub: &Hub, addr: SocketAddr, peer: &Peer, nonce: &str, body: &Value) -> Result<(), String> {
    let me = hub.peers.lock().map(|p| p.me()).unwrap_or_default();
    let body = body.to_string();
    let time = super::links::now_secs().to_string();
    let sig = mac(&peer.key, &offer_msg(&time, nonce, &body)).ok_or("bad pair key")?;
    let r = agent()
        .post(&format!("http://{addr}/api/offer"))
        .set("Content-Type", "application/json")
        .set(PEER_HEADER, &me)
        .set(TIME_HEADER, &time)
        .set(NONCE_HEADER, nonce)
        .set(SIG_HEADER, &hex(sig.as_ref()))
        .send_string(&body);
    match r {
        Ok(r) if r.status() == 200 => Ok(()),
        Ok(r) => Err(format!("it answered {}", r.status())),
        Err(ureq::Error::Status(401, _)) => Err("it refused the offer (check both clocks, or pair again)".into()),
        Err(ureq::Error::Status(429, _)) => Err("it has too many offers waiting, or is refusing for a while after wrong tries; try again later".into()),
        Err(e) => Err(format!("it didn't answer: {e}")),
    }
}
