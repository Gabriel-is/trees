//! Phones (or any browser) signed in to the phone page.
//!
//! The QR code holds a short-lived code that works once. Opening it swaps it
//! for a random token of that phone's own, kept in an HttpOnly cookie. The
//! home key is never in the link, the page or the cookie, so a photo of an
//! old QR code or a phone's browser history signs nobody in, and one phone
//! can be forgotten without touching the others.
//!
//! What's saved (`share_phones.json`) is a hash of each token mixed with the
//! home key: the file alone signs nobody in, and a new home key ends every
//! sign-in made under the old one.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::links::{new_token, token_shape_ok};

/// How long a QR code works.
pub const CODE_TTL: Duration = Duration::from_secs(300);
/// The window shows a fresh code when the current one has less left than this.
const CODE_REFRESH: Duration = Duration::from_secs(60);
/// How long a phone stays signed in.
pub const SESSION_SECS: u64 = 30 * 24 * 3600;
/// Most phones remembered; the longest unused goes first.
pub const MAX_PHONES: usize = 20;
/// "Last used" is only written this often.
const TOUCH_SECS: u64 = 600;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Phone {
    /// Only for the list (Forget); signs nothing in.
    pub id: String,
    /// "iPhone", "Android phone"...
    pub name: String,
    hash: String,
    /// Unix seconds.
    pub created: u64,
    pub last_used: u64,
    pub expires: u64,
}

#[derive(Default)]
pub struct Phones {
    list: Vec<Phone>,
    file: Option<PathBuf>,
    /// Codes not used yet, and when each stops working. Never saved.
    codes: Vec<(String, Instant)>,
}

fn token_hash(home_key: &str, token: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"trees-phone\n");
    h.update(home_key.as_bytes());
    h.update(b"\n");
    h.update(token.as_bytes());
    super::pair::hex(&h.finalize())
}

/// What kind of device a browser says it is, in our own words (nothing from
/// the header itself is kept).
pub fn device_kind(user_agent: &str) -> &'static str {
    let has = |s: &str| user_agent.contains(s);
    if has("iPhone") {
        "iPhone"
    } else if has("iPad") {
        "iPad"
    } else if has("Android") && has("Mobile") {
        "Android phone"
    } else if has("Android") {
        "Android tablet"
    } else if has("Macintosh") {
        "Mac or iPad browser"
    } else if has("Windows") {
        "Windows browser"
    } else {
        "Browser"
    }
}

impl Phones {
    pub fn load(file: PathBuf) -> Phones {
        let mut list: Vec<Phone> = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        list.retain(|p| p.hash.len() == 64);
        Phones { list, file: Some(file), codes: Vec::new() }
    }

    fn save(&self) {
        let Some(file) = &self.file else { return };
        if let Some(d) = file.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Ok(t) = serde_json::to_string_pretty(&self.list) {
            let tmp = file.with_extension("json.tmp");
            if std::fs::write(&tmp, t).is_ok() {
                let _ = std::fs::rename(&tmp, file);
            }
        }
    }

    /// The code to show now: the current unused one, or a new one when it was
    /// used or is about to run out.
    pub fn code(&mut self, now: Instant) -> String {
        self.codes.retain(|(_, until)| now < *until);
        if let Some((c, _)) = self.codes.iter().find(|(_, until)| *until - now > CODE_REFRESH) {
            return c.clone();
        }
        let c = new_token();
        self.codes.push((c.clone(), now + CODE_TTL));
        c
    }

    /// Swaps a code for a new phone's token. A code works once.
    pub fn redeem(&mut self, code: &str, home_key: &str, user_agent: &str, now: Instant, unix: u64) -> Option<String> {
        if home_key.is_empty() || !self.use_up(code, now) {
            return None;
        }
        self.list.retain(|p| unix < p.expires);
        while self.list.len() >= MAX_PHONES {
            let oldest = (0..self.list.len()).min_by_key(|i| self.list[*i].last_used)?;
            self.list.remove(oldest);
        }
        let token = new_token();
        self.list.push(Phone {
            id: new_token(),
            name: device_kind(user_agent).into(),
            hash: token_hash(home_key, &token),
            created: unix,
            last_used: unix,
            expires: unix + SESSION_SECS,
        });
        self.save();
        Some(token)
    }

    /// Ends a code; true if it was a live one.
    pub fn use_up(&mut self, code: &str, now: Instant) -> bool {
        let before = self.codes.len();
        let mut live = false;
        self.codes.retain(|(c, until)| {
            let hit = super::same(c, code);
            live |= hit && now < *until;
            !hit
        });
        live && self.codes.len() < before
    }

    /// Is this the token of a signed-in phone?
    pub fn check(&mut self, token: &str, home_key: &str, unix: u64) -> bool {
        if home_key.is_empty() || !token_shape_ok(token) {
            return false;
        }
        let h = token_hash(home_key, token);
        let Some(p) = self.list.iter_mut().find(|p| super::same(&p.hash, &h)) else { return false };
        if unix >= p.expires {
            return false;
        }
        if unix.saturating_sub(p.last_used) >= TOUCH_SECS {
            p.last_used = unix;
            self.save();
        }
        true
    }

    pub fn forget(&mut self, id: &str) {
        self.list.retain(|p| p.id != id);
        self.save();
    }

    /// Signs every phone out and ends every code.
    pub fn clear(&mut self) {
        self.codes.clear();
        if !self.list.is_empty() {
            self.list.clear();
            self.save();
        }
    }

    pub fn drop_codes(&mut self) {
        self.codes.clear();
    }

    /// Signed-in phones, last used first.
    pub fn live(&self, unix: u64) -> Vec<Phone> {
        let mut v: Vec<Phone> = self.list.iter().filter(|p| unix < p.expires).cloned().collect();
        v.sort_by(|a, b| b.last_used.cmp(&a.last_used));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "TESTKEY234";

    #[test]
    fn the_limits_are_the_decided_ones() {
        assert_eq!((CODE_TTL, CODE_REFRESH), (Duration::from_secs(300), Duration::from_secs(60)));
        assert_eq!((SESSION_SECS, MAX_PHONES, TOUCH_SECS), (2_592_000, 20, 600));
    }

    #[test]
    fn a_code_works_once_and_not_for_long() {
        let mut p = Phones::default();
        let t0 = Instant::now();
        let c = p.code(t0);
        assert_eq!(p.code(t0 + Duration::from_secs(10)), c, "the QR code stays put while it's good");
        let token = p.redeem(&c, KEY, "iPhone", t0, 1000).unwrap();
        assert!(p.check(&token, KEY, 1000));
        assert!(p.redeem(&c, KEY, "iPhone", t0, 1000).is_none(), "used");
        let c2 = p.code(t0);
        assert_ne!(c, c2, "a used code is replaced");
        assert!(p.redeem(&c2, KEY, "", t0 + CODE_TTL, 1000).is_none(), "ran out");
        // About to run out: a new one is shown, the old one still works.
        let c3 = p.code(t0);
        let late = t0 + CODE_TTL - Duration::from_secs(30);
        assert_ne!(p.code(late), c3);
        assert!(p.redeem(&c3, KEY, "", late, 1000).is_some());
        assert!(p.redeem("", KEY, "", t0, 1000).is_none() && p.redeem(&new_token(), KEY, "", t0, 1000).is_none());
    }

    #[test]
    fn sign_ins_end_by_time_by_forget_and_by_a_new_key() {
        let mut p = Phones::default();
        let t0 = Instant::now();
        let sign_in = |p: &mut Phones| {
            let c = p.code(t0);
            p.redeem(&c, KEY, "Android Mobile", t0, 1000).unwrap()
        };
        let (a, b) = (sign_in(&mut p), sign_in(&mut p));
        assert!(!p.check(&a, KEY, 1000 + SESSION_SECS));
        assert!(!p.check(&a, "OTHERKEY56", 1000), "a new home key ends it");
        assert!(!p.check(&a, "", 1000));
        let a_id = p.list[0].id.clone();
        p.forget(&a_id);
        assert!(!p.check(&a, KEY, 1000) && p.check(&b, KEY, 1000), "only that phone");
        p.clear();
        assert!(!p.check(&b, KEY, 1000) && p.live(1000).is_empty());
        for _ in 0..MAX_PHONES + 5 {
            sign_in(&mut p);
        }
        assert_eq!(p.live(1000).len(), MAX_PHONES);
    }

    #[test]
    fn only_hashes_are_saved() {
        let d = crate::share::test_dir("phones");
        let f = d.join("share_phones.json");
        let mut p = Phones::load(f.clone());
        let c = p.code(Instant::now());
        let token = p.redeem(&c, KEY, "Mozilla/5.0 (iPhone; <b>)", Instant::now(), 1000).unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(!text.contains(&token) && !text.contains(&c) && !text.contains(KEY) && !text.contains("<b>"), "{text}");
        let mut again = Phones::load(f);
        assert!(again.check(&token, KEY, 1000), "still signed in after a restart");
        assert_eq!(again.live(1000)[0].name, "iPhone");
        std::fs::remove_dir_all(&d).ok();
    }
}
