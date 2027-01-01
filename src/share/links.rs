//! Share links: an unguessable token for exactly one file, with an expiry
//! and a download count. They live in `share_links.json` in the config
//! folder, so they keep working across restarts until they run out or are
//! revoked. A token only ever maps to the absolute path stored with it:
//! nothing in a request can name another file.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// How long a link works.
const TTL_SECS: u64 = 24 * 3600;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Link {
    pub token: String,
    /// The one file this link serves (absolute).
    pub path: PathBuf,
    /// The file name shown on the download page.
    pub name: String,
    /// Size when the link was made (the page shows the current size).
    pub size: u64,
    /// Unix seconds.
    pub created: u64,
    pub expires: u64,
    pub downloads: u64,
    /// Made by "Send to": the device it went to (the list says so).
    #[serde(default)]
    pub sent_to: Option<String>,
}

impl Link {
    pub fn expired(&self, now: u64) -> bool {
        now >= self.expires
    }
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct LinkStore {
    pub links: Vec<Link>,
    /// Where it saves (None = memory only, for tests).
    #[serde(skip)]
    pub file: Option<PathBuf>,
}

/// 128 random bits as 32 hex characters.
pub fn new_token() -> String {
    let mut raw = [0u8; 16];
    getrandom::getrandom(&mut raw).expect("the OS random number generator");
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

/// Looks like one of our tokens (checked before any lookup).
pub fn token_shape_ok(t: &str) -> bool {
    t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl LinkStore {
    pub fn load(file: PathBuf) -> LinkStore {
        let mut s: LinkStore = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        s.links.retain(|l| token_shape_ok(&l.token) && l.path.is_absolute());
        s.file = Some(file);
        s
    }

    pub fn save(&self) {
        let Some(file) = &self.file else { return };
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let tmp = file.with_extension("json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(tmp, file);
            }
        }
    }

    /// A new link for one file. Folders, missing files and relative paths
    /// are refused.
    pub fn create(&mut self, path: &Path, now: u64, sent_to: Option<String>) -> Result<Link, String> {
        if !path.is_absolute() {
            return Err("only files with a full path can be shared".into());
        }
        let meta = std::fs::metadata(path).map_err(|_| "that file isn't there".to_string())?;
        if !meta.is_file() {
            return Err("only single files can be shared, not folders".into());
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
        let link = Link { token: new_token(), path: path.to_path_buf(), name, size: meta.len(), created: now, expires: now + TTL_SECS, downloads: 0, sent_to };
        self.prune(now);
        self.links.push(link.clone());
        self.save();
        Ok(link)
    }

    /// The live link for `token` (expired and unknown ones are None).
    pub fn get(&self, token: &str, now: u64) -> Option<&Link> {
        if !token_shape_ok(token) {
            return None;
        }
        self.links.iter().find(|l| l.token == token && !l.expired(now))
    }

    pub fn revoke(&mut self, token: &str) -> bool {
        let before = self.links.len();
        self.links.retain(|l| l.token != token);
        let gone = self.links.len() != before;
        if gone {
            self.save();
        }
        gone
    }

    pub fn count_download(&mut self, token: &str) {
        if let Some(l) = self.links.iter_mut().find(|l| l.token == token) {
            l.downloads += 1;
            self.save();
        }
    }

    /// Drops links that ran out (keeps the file small).
    pub fn prune(&mut self, now: u64) {
        let before = self.links.len();
        self.links.retain(|l| !l.expired(now));
        if self.links.len() != before {
            self.save();
        }
    }

    /// Live links, newest first.
    pub fn live(&self, now: u64) -> Vec<Link> {
        let mut v: Vec<Link> = self.links.iter().filter(|l| !l.expired(now)).cloned().collect();
        v.sort_by(|a, b| b.created.cmp(&a.created));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_128_bit_and_unique() {
        let a = new_token();
        let b = new_token();
        assert_eq!(a.len(), 32);
        assert!(token_shape_ok(&a));
        assert_ne!(a, b);
        assert!(!token_shape_ok("../../etc/passwd"));
        assert!(!token_shape_ok(&a[..31]));
        assert!(!token_shape_ok(&a.to_uppercase().replace(|c: char| c.is_ascii_digit(), "A")));
    }

    #[test]
    fn links_expire_and_revoke() {
        let dir = crate::share::test_dir("links");
        let f = dir.join("a.txt");
        std::fs::write(&f, b"hello").unwrap();
        let store_file = dir.join("share_links.json");
        let mut s = LinkStore::load(store_file.clone());
        let l = s.create(&f, 1000, None).unwrap();
        assert_eq!(l.size, 5);
        assert_eq!(l.name, "a.txt");
        // A day.
        assert!(s.get(&l.token, 1000 + 86_399).is_some());
        assert!(s.get(&l.token, 1000 + 86_400).is_none(), "expired at the deadline");
        // Persisted: a new store sees it.
        let s2 = LinkStore::load(store_file.clone());
        assert_eq!(s2.links.len(), 1);
        assert!(s.revoke(&l.token));
        assert!(s.get(&l.token, 1050).is_none());
        assert!(LinkStore::load(store_file).links.is_empty());
        // Expired links are pruned when a new one is made.
        let a = s.create(&f, 0, None).unwrap();
        let _b = s.create(&f, 86_400, None).unwrap();
        assert!(s.links.iter().all(|l| l.token != a.token));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn only_files_can_be_shared() {
        let dir = crate::share::test_dir("links-files");
        let mut s = LinkStore::default();
        assert!(s.create(&dir, 0, None).is_err(), "folders are refused");
        assert!(s.create(Path::new("relative.txt"), 0, None).is_err());
        assert!(s.create(&dir.join("missing.bin"), 0, None).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
