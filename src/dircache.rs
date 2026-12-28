//! "Is this folder there?" for the sidebar, answered without touching the disk
//! on the UI thread.
//!
//! `Path::is_dir` on a pinned NAS share or a mapped drive whose server is asleep
//! waits for the SMB timeout (often 20-60 s), and the sidebar asks for every
//! Place, pin and group member on every frame. Here each path is checked on a
//! background thread at most every [`TTL`]; draw code reads the last answer.
//! A path never seen before counts as present until its first check lands, so a
//! working sidebar doesn't flicker.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How old an answer may get before the next look re-checks it.
pub const TTL: Duration = Duration::from_secs(5);

/// What a background look found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    Missing,
    File,
    Folder,
}

fn look(p: &Path) -> Seen {
    match std::fs::metadata(p) {
        Ok(m) if m.is_dir() => Seen::Folder,
        Ok(_) => Seen::File,
        Err(_) => Seen::Missing,
    }
}

#[derive(Clone, Copy)]
struct Slot {
    seen: Option<Seen>,
    checked: Option<Instant>,
    pending: bool,
}

type Check = Arc<dyn Fn(&Path) -> Seen + Send + Sync>;
type Wake = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct DirCache {
    slots: Arc<Mutex<HashMap<PathBuf, Slot>>>,
    check: Check,
    wake: Wake,
    ttl: Duration,
}

impl DirCache {
    /// `wake` runs when an answer changed (request a repaint).
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::with_check(look, wake, TTL)
    }

    pub fn with_check(check: impl Fn(&Path) -> Seen + Send + Sync + 'static, wake: impl Fn() + Send + Sync + 'static, ttl: Duration) -> Self {
        DirCache { slots: Arc::default(), check: Arc::new(check), wake: Arc::new(wake), ttl }
    }

    /// The last answer for `p` (true until the first check says otherwise).
    /// Starts a background re-check when the answer is older than the TTL.
    pub fn is_dir(&self, p: &Path) -> bool {
        self.known(p).unwrap_or(true)
    }

    /// A folder the sidebar keeps an eye on is known to be missing right now
    /// (its server is asleep, its drive is unplugged). Only reads what's
    /// already known: a path nobody watches, such as a file being opened, or
    /// an answer gone old, is never "missing".
    pub fn gone(&self, p: &Path) -> bool {
        let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        // While a re-check runs (it can wait on the server for a minute) the
        // last answer stands.
        slots.get(p).is_some_and(|s| s.seen == Some(Seen::Missing) && (s.pending || s.checked.is_some_and(|t| t.elapsed() < self.ttl)))
    }

    /// The last answer, or None before the first check finished.
    pub fn known(&self, p: &Path) -> Option<bool> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let s = slots.entry(p.to_path_buf()).or_insert(Slot { seen: None, checked: None, pending: false });
        let stale = s.checked.is_none_or(|t| t.elapsed() >= self.ttl);
        let answer = s.seen.map(|s| s == Seen::Folder);
        if stale && !s.pending {
            s.pending = true;
            drop(slots);
            self.spawn(p.to_path_buf());
        }
        answer
    }

    /// Forget every answer (a drive came or went): the next look re-checks.
    pub fn invalidate(&self) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        for s in slots.values_mut() {
            s.checked = None;
        }
    }

    fn spawn(&self, p: PathBuf) {
        let key = p.clone();
        let (slots, check, wake) = (self.slots.clone(), self.check.clone(), self.wake.clone());
        let run = move || {
            let now = check(&p);
            let mut map = slots.lock().unwrap_or_else(|e| e.into_inner());
            let s = map.entry(p).or_insert(Slot { seen: None, checked: None, pending: false });
            let changed = s.seen != Some(now);
            *s = Slot { seen: Some(now), checked: Some(Instant::now()), pending: false };
            drop(map);
            if changed {
                wake();
            }
        };
        if std::thread::Builder::new().name("dir-check".into()).spawn(run).is_err() {
            // No thread: try again on a later frame.
            if let Some(s) = self.slots.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&key) {
                s.pending = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn wait_for(f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(5), "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn slow_check_never_blocks_the_caller() {
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let g = gate.clone();
        let c = DirCache::with_check(move |_| { let _x = g.lock(); Seen::Missing }, || {}, Duration::from_secs(60));
        let t = Instant::now();
        // Unknown counts as present; a stuck check doesn't stall the frame.
        assert!(c.is_dir(Path::new(r"\\nas\share")));
        assert!(c.is_dir(Path::new(r"\\nas\share")));
        assert!(t.elapsed() < Duration::from_millis(500));
        drop(held);
        wait_for(|| c.known(Path::new(r"\\nas\share")) == Some(false));
        assert!(!c.is_dir(Path::new(r"\\nas\share")));
    }

    /// Opening a file twice: neither asking about it nor a finished check may
    /// make it look missing.
    #[test]
    fn files_and_unwatched_paths_are_never_gone() {
        let f = std::env::temp_dir().join(format!("trees-dircache-{}.txt", std::process::id()));
        std::fs::write(&f, b"x").unwrap();
        let c = DirCache::new(|| {});
        for _ in 0..3 {
            assert!(!c.gone(&f));
        }
        assert!(c.slots.lock().unwrap().is_empty(), "asking doesn't start watching");
        c.is_dir(&f);
        wait_for(|| c.known(&f) == Some(false));
        assert!(!c.gone(&f), "a file isn't a folder, but it's there");
        std::fs::remove_file(&f).unwrap();
        assert!(!c.gone(Path::new("never asked about")));
    }

    #[test]
    fn a_missing_folder_is_gone_until_the_answer_gets_old() {
        let c = DirCache::with_check(|_| Seen::Missing, || {}, Duration::from_millis(300));
        let p = Path::new(r"\\nas\share");
        c.is_dir(p);
        wait_for(|| c.known(p) == Some(false));
        assert!(c.gone(p));
        std::thread::sleep(Duration::from_millis(350));
        assert!(!c.gone(p), "old news: look again");
    }

    #[test]
    fn one_check_per_ttl_and_wakes_on_change() {
        let calls = Arc::new(AtomicUsize::new(0));
        let wakes = Arc::new(AtomicUsize::new(0));
        let (n, w) = (calls.clone(), wakes.clone());
        let c = DirCache::with_check(move |_| { n.fetch_add(1, Ordering::SeqCst); Seen::Folder }, move || { w.fetch_add(1, Ordering::SeqCst); }, Duration::from_secs(60));
        let p = Path::new("x");
        c.is_dir(p);
        wait_for(|| c.known(p).is_some());
        for _ in 0..100 {
            c.is_dir(p);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        c.invalidate();
        c.is_dir(p);
        wait_for(|| calls.load(Ordering::SeqCst) == 2);
        std::thread::sleep(Duration::from_millis(20));
        // Same answer again: no extra repaint.
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }
}
