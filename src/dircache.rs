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

pub fn look(p: &Path) -> Seen {
    match std::fs::metadata(p) {
        Ok(m) if m.is_dir() => Seen::Folder,
        Ok(_) => Seen::File,
        Err(_) => Seen::Missing,
    }
}

/// The longest the window waits for a disk or another computer.
pub const WAIT: Duration = Duration::from_millis(500);

/// Asks about all these paths at once, each on its own thread, and waits up to
/// `wait` for the answers altogether. None: no answer yet. Windows takes 20 s
/// and more to say that another computer isn't there.
pub fn ask_all<T: Send + 'static>(paths: &[PathBuf], wait: Duration, ask: impl Fn(&Path) -> T + Send + Sync + 'static) -> Vec<Option<T>> {
    ask_each(&paths.iter().map(|p| (p.clone(), wait)).collect::<Vec<_>>(), ask)
}

/// The same with a time for each: no longer altogether than the longest.
pub fn ask_each<T: Send + 'static>(paths: &[(PathBuf, Duration)], ask: impl Fn(&Path) -> T + Send + Sync + 'static) -> Vec<Option<T>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let ask = Arc::new(ask);
    for (i, (p, _)) in paths.iter().cloned().enumerate() {
        let (tx, ask) = (tx.clone(), ask.clone());
        // No thread: it stays without an answer.
        let _ = std::thread::Builder::new().name("disk-question".into()).spawn(move || tx.send((i, ask(&p))));
    }
    drop(tx);
    let began = Instant::now();
    let mut out: Vec<Option<T>> = paths.iter().map(|_| None).collect();
    // The longest time of those still without an answer.
    while let Some(wait) = paths.iter().zip(&out).filter(|(_, a)| a.is_none()).map(|(p, _)| p.1).max() {
        let Ok((i, a)) = rx.recv_timeout(wait.saturating_sub(began.elapsed())) else { break };
        out[i] = Some(a);
    }
    out
}

/// What's at `p`, if that can be told soon.
pub fn soon(p: &Path) -> Option<Seen> {
    ask_all(&[p.to_path_buf()], WAIT, look).pop().flatten()
}

/// Whether to go into `p` as a folder. Without an answer its name decides: a
/// tab shows that it's waiting, and what went wrong.
pub fn folder_soon(p: &Path) -> bool {
    as_folder(p, soon(p))
}

pub fn as_folder(p: &Path, seen: Option<Seen>) -> bool {
    seen.map_or_else(|| p.extension().is_none(), |s| s == Seen::Folder)
}

/// Which of the saved tabs' folders are still to be opened: all but those that
/// are surely gone. One whose computer is off stays, and its tab says so.
pub fn still_folders(paths: &[PathBuf], wait: Duration, gone: impl Fn(&Path) -> bool + Send + Sync + 'static) -> Vec<bool> {
    ask_all(paths, wait, gone).into_iter().map(|g| g != Some(true)).collect()
}

/// No folder there, and its disk or computer says so itself.
pub fn surely_gone(p: &Path) -> bool {
    match std::fs::metadata(p) {
        Ok(m) => !m.is_dir(),
        // Windows says the same where the whole drive is missing: that one was
        // unplugged, and the folder may well be on it.
        Err(e) => says_gone(&e) && drive_there(p),
    }
}

/// The drive that `p` is on answers.
fn drive_there(p: &Path) -> bool {
    p.ancestors().last().is_some_and(|drive| std::fs::metadata(drive).is_ok())
}

/// `e`, from reading `p`, or that the whole drive isn't there.
pub fn or_no_drive(p: &Path, e: std::io::Error) -> std::io::Error {
    if says_gone(&e) && !drive_there(p) { std::io::ErrorKind::NotConnected.into() } else { e }
}

/// On this hangs whether a saved tab is thrown away.
fn says_gone(e: &std::io::Error) -> bool {
    // Rust says "not found" for a computer that's off, too.
    if cfg!(windows) { matches!(e.raw_os_error(), Some(2 | 3)) } else { e.kind() == std::io::ErrorKind::NotFound }
}

#[derive(Clone, Copy)]
struct Slot {
    seen: Option<Seen>,
    checked: Option<Instant>,
    pending: bool,
}

/// Ends the wait for an answer however the look ends.
struct Asked(Arc<Mutex<HashMap<PathBuf, Slot>>>, PathBuf);

impl Drop for Asked {
    fn drop(&mut self) {
        if let Some(s) = self.0.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&self.1).filter(|s| s.pending) {
            // It crashed: nobody knows, until the next look.
            *s = Slot { seen: None, checked: Some(Instant::now()), pending: false };
        }
    }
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
            let _asked = Asked(slots.clone(), p.clone());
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

    /// Only "no such file" and "no such folder" are. A computer that's off, a
    /// wrong password, a locked or sleeping drive: the tab stays.
    #[cfg(windows)]
    #[test]
    fn only_a_disk_that_says_so_means_gone() {
        for (code, gone) in [(2, true), (3, true), (5, false), (21, false), (32, false), (51, false), (53, false), (59, false), (64, false), (67, false), (121, false), (1219, false), (1231, false), (1326, false)] {
            assert_eq!(says_gone(&std::io::Error::from_raw_os_error(code)), gone, "{code}");
        }
        assert!(!says_gone(&std::io::ErrorKind::NotFound.into()), "without a number nobody said so");
        // Windows answers 123 here: no such name can be.
        assert!(!surely_gone(&std::env::temp_dir().join("a?b")));
    }

    /// Windows answers 3 for a letter that no drive has, as for a folder that's gone.
    #[cfg(windows)]
    #[test]
    fn a_drive_that_was_unplugged_keeps_its_tabs() {
        let none = ('A'..='Z').map(|c| PathBuf::from(format!(r"{c}:\"))).find(|d| std::fs::metadata(d).is_err_and(|e| e.raw_os_error() == Some(3))).expect("a free letter");
        for p in [none.clone(), none.join("films"), none.join(r"films\2026")] {
            assert_eq!(std::fs::metadata(&p).unwrap_err().raw_os_error(), Some(3));
            assert!(!surely_gone(&p), "{}", p.display());
            let says = crate::tab::read_listing(&p, Default::default(), None).err().map(|e| crate::tab::friendly_io(&e)).unwrap();
            assert!(says.contains("Plug it in"), "{says}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_a_disk_that_says_so_means_gone() {
        use std::io::ErrorKind::*;
        for (kind, gone) in [(NotFound, true), (PermissionDenied, false), (TimedOut, false), (HostUnreachable, false), (StaleNetworkFileHandle, false)] {
            assert_eq!(says_gone(&kind.into()), gone, "{kind:?}");
        }
        // "Not a folder", which isn't "not there".
        assert!(Path::new("/etc/hosts").is_file() && !surely_gone(Path::new("/etc/hosts/x")));
    }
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

    #[test]
    fn nobody_waits_longer_than_said() {
        let paths: Vec<PathBuf> = ["here", "off", "gone", "off too"].map(PathBuf::from).into();
        let ask = |p: &Path| {
            if p.to_string_lossy().starts_with("off") {
                std::thread::sleep(Duration::from_secs(60));
            }
            if p.ends_with("slow") {
                std::thread::sleep(Duration::from_secs(3));
            }
            p.ends_with("gone")
        };
        let t = Instant::now();
        assert_eq!(ask_all(&paths, Duration::from_secs(2), ask), [Some(false), None, Some(true), None]);
        assert_eq!(still_folders(&paths, Duration::from_secs(2), ask), [true, true, false, true]);
        assert!(t.elapsed() < Duration::from_secs(30), "{:?}", t.elapsed());
        // Who answered doesn't keep the others' time.
        let t = Instant::now();
        assert_eq!(ask_each(&[("here".into(), Duration::from_secs(60)), ("off".into(), Duration::from_secs(1))], ask), [Some(false), None]);
        assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
        // One that gives up sooner doesn't take a slow one's time.
        assert_eq!(ask_each(&[("off".into(), Duration::from_secs(1)), ("slow".into(), Duration::from_secs(50))], ask), [None, Some(false)]);
        // All there: no waiting at all.
        let t = Instant::now();
        assert_eq!(still_folders(&paths[..1], Duration::from_secs(60), ask), [true]);
        assert!(t.elapsed() < Duration::from_secs(20));
        assert_eq!(WAIT, Duration::from_millis(500));
    }

    /// Answers that come in one after the other don't start the time again.
    #[test]
    fn each_answer_doesnt_start_the_wait_again() {
        let all: Vec<(PathBuf, Duration)> = ["1", "2", "3", "60"].map(|s| (s.into(), Duration::from_secs(4))).into();
        let t = Instant::now();
        let got = ask_each(&all, |p| std::thread::sleep(Duration::from_secs(p.to_str().unwrap().parse().unwrap())));
        assert_eq!(got, [Some(()), Some(()), Some(()), None]);
        assert!(t.elapsed() < Duration::from_secs(6), "4 s, not 3 + 4: {:?}", t.elapsed());
    }

    #[test]
    fn what_cant_be_told_goes_by_its_name() {
        for (p, seen, yes) in [("a", None, true), ("a.txt", None, false), ("a", Some(Seen::File), false), ("a", Some(Seen::Missing), false), ("a.txt", Some(Seen::Folder), true)] {
            assert_eq!(as_folder(Path::new(p), seen), yes, "{p} {seen:?}");
        }
        let d = std::env::temp_dir().join(format!("trees-gone-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("file"), b"x").unwrap();
        assert!(folder_soon(&d) && !folder_soon(&d.join("file")));
        assert!(!surely_gone(&d) && surely_gone(&d.join("file")) && surely_gone(&d.join("no")) && surely_gone(&d.join("no/no")));
        std::fs::remove_dir_all(&d).unwrap();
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

    /// A look that crashed is over, and another comes.
    #[test]
    fn a_crashed_look_doesnt_stand_for_an_answer() {
        let calls = Arc::new(AtomicUsize::new(0));
        let n = calls.clone();
        let look = move |_: &Path| match n.fetch_add(1, Ordering::SeqCst) {
            0 => Seen::Missing,
            1 => panic!("for the test"),
            _ => Seen::Folder,
        };
        // An answer lasts for the whole test, except where it's called old.
        let c = DirCache::with_check(look, || {}, Duration::from_secs(3600));
        let p = Path::new("x");
        wait_for(|| c.known(p) == Some(false));
        assert!(c.gone(p));
        c.invalidate();
        c.known(p);
        wait_for(|| calls.load(Ordering::SeqCst) == 2 && !c.slots.lock().unwrap()[p].pending);
        assert!(!c.gone(p) && c.known(p).is_none(), "nobody knows");
        c.invalidate();
        wait_for(|| c.known(p) == Some(true));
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
