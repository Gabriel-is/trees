//! How much a folder holds with everything in it, for the preview pane and the
//! info card. Counted on a thread, and again when the folder is shown anew or
//! the listing it's in was read again. Meanwhile the last answer stays. Nothing
//! is counted for what's no longer on screen.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::entries::human_size;

/// At least this long between two counts of a folder, and this many times as
/// long as the last one took: a big copy reads the listing again all the time.
const REST: Duration = Duration::from_secs(2);
const REST_TIMES: u32 = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Total {
    bytes: u64,
    /// Folders further in that couldn't be read.
    unread: u64,
}

/// What to show. `t`: None until it's counted, Some(None) if it can't be.
pub fn label(t: Option<Option<Total>>) -> String {
    match t {
        None => "working it out…".into(),
        Some(None) => "couldn't be read".into(),
        Some(Some(t)) if t.unread > 0 => format!("{}, without {} folder{} that couldn't be read", human_size(t.bytes), t.unread, if t.unread == 1 { "" } else { "s" }),
        Some(Some(t)) => human_size(t.bytes),
    }
}

/// None if `dir` can't be read, or it was called off. A link holds nothing
/// itself, and isn't followed.
fn count(dir: &Path, off: &AtomicBool) -> Option<Total> {
    if std::fs::symlink_metadata(dir).is_ok_and(|m| !m.is_dir()) {
        return Some(Total::default());
    }
    count_in(dir, off)
}

fn count_in(dir: &Path, off: &AtomicBool) -> Option<Total> {
    let mut t = Total::default();
    for e in std::fs::read_dir(dir).ok()? {
        if off.load(Ordering::Relaxed) {
            return None;
        }
        let Ok(m) = e.as_ref().map_err(|_| ()).and_then(|e| std::fs::symlink_metadata(e.path()).map_err(|_| ())) else { continue };
        if !m.is_dir() {
            t.bytes += m.len();
            continue;
        }
        match count_in(&e.expect("it has metadata").path(), off) {
            Some(inner) => {
                t.bytes += inner.bytes;
                t.unread += inner.unread;
            }
            None => t.unread += 1,
        }
    }
    Some(t)
}

struct Slot {
    total: Option<Option<Total>>,
    /// The reading of the listing it was last counted for.
    listing: u64,
    wanted: u64,
    going: Option<Arc<AtomicBool>>,
    /// When the last count ended, and how long it took.
    done: Option<(Instant, Duration)>,
}

type Count = Arc<dyn Fn(&Path, &AtomicBool) -> Option<Total> + Send + Sync>;
type Answer = (PathBuf, Arc<AtomicBool>, Option<Total>, Duration);

pub struct FolderTotals {
    slots: HashMap<PathBuf, Slot>,
    frame: u64,
    rest: Duration,
    count: Count,
    tx: Sender<Answer>,
    rx: Receiver<Answer>,
    ctx: eframe::egui::Context,
}

impl FolderTotals {
    pub fn new(ctx: eframe::egui::Context) -> Self {
        Self::with(count, REST, ctx)
    }

    fn with(count: impl Fn(&Path, &AtomicBool) -> Option<Total> + Send + Sync + 'static, rest: Duration, ctx: eframe::egui::Context) -> Self {
        let (tx, rx) = channel();
        FolderTotals { slots: HashMap::new(), frame: 1, rest, count: Arc::new(count), tx, rx, ctx }
    }

    /// Once per frame, before drawing.
    pub fn poll(&mut self) {
        self.frame += 1;
        while let Ok((path, run, total, took)) = self.rx.try_recv() {
            let Some(s) = self.slots.get_mut(&path) else { continue };
            // Not one that was called off: it may have stopped halfway.
            if s.going.as_ref().is_some_and(|g| Arc::ptr_eq(g, &run)) {
                (s.going, s.total, s.done) = (None, Some(total), Some((Instant::now(), took)));
            }
        }
        for s in self.slots.values_mut().filter(|s| s.wanted + 1 < self.frame) {
            if let Some(g) = s.going.take() {
                g.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Call in every frame that shows it. `listing` changes when the listing
    /// that `path` is in, or that it is, was read again.
    pub fn get(&mut self, path: &Path, listing: u64) -> Option<Option<Total>> {
        let frame = self.frame;
        let s = self.slots.entry(path.to_path_buf()).or_insert(Slot { total: None, listing: listing.wrapping_sub(1), wanted: 0, going: None, done: None });
        let back = s.wanted + 1 < frame;
        s.wanted = frame;
        if back {
            s.listing = listing.wrapping_sub(1); // due, as soon as it may
        }
        if s.going.is_some() || s.listing == listing {
            return s.total;
        }
        if let Some((at, took)) = s.done {
            let wait = self.rest.max(took * REST_TIMES).saturating_sub(at.elapsed());
            if !wait.is_zero() {
                self.ctx.request_repaint_after(wait);
                return s.total;
            }
        }
        let run = Arc::new(AtomicBool::new(false));
        let (tx, ctx, count, p, r) = (self.tx.clone(), self.ctx.clone(), self.count.clone(), path.to_path_buf(), run.clone());
        let work = move || {
            let began = Instant::now();
            // One that crashed couldn't be counted: it's not still going.
            let t = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| count(&p, &r))).ok().flatten();
            let _ = tx.send((p, r, t, began.elapsed()));
            ctx.request_repaint();
        };
        // No thread to be had: at the next frame, then.
        if crate::saver::start("folder-total", work) {
            (s.going, s.listing) = (Some(run), listing);
        }
        s.total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const A: &str = "a";

    /// Frames that show `path`, until no count is going.
    fn settle(f: &mut FolderTotals, path: &str, listing: u64) -> Option<Option<Total>> {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            f.poll();
            let t = f.get(Path::new(path), listing);
            if f.slots[Path::new(path)].going.is_none() && f.slots[Path::new(path)].listing == listing {
                return t;
            }
            assert!(Instant::now() < until, "still going");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn counting(rest: Duration) -> (FolderTotals, Arc<AtomicUsize>) {
        let n = Arc::new(AtomicUsize::new(0));
        let m = n.clone();
        let count = move |_: &Path, _: &AtomicBool| Some(Total { bytes: m.fetch_add(1, Ordering::SeqCst) as u64 + 1, unread: 0 });
        (FolderTotals::with(count, rest, Default::default()), n)
    }

    #[test]
    fn a_total_is_counted_again_when_something_changed() {
        let (mut f, n) = counting(Duration::ZERO);
        let bytes = |t: Option<Option<Total>>| t.unwrap().unwrap().bytes;
        assert_eq!(f.get(Path::new(A), 7), None, "not counted yet");
        assert_eq!(bytes(settle(&mut f, A, 7)), 1);
        // Just staying on screen is no reason.
        for _ in 0..50 {
            f.poll();
            assert_eq!(bytes(f.get(Path::new(A), 7)), 1);
        }
        assert_eq!(n.load(Ordering::SeqCst), 1);
        // The listing was read again. The old answer stays until then.
        f.poll();
        assert_eq!(bytes(f.get(Path::new(A), 8)), 1);
        assert_eq!(bytes(settle(&mut f, A, 8)), 2);
        // Away and back.
        f.poll();
        f.poll();
        assert_eq!(bytes(f.get(Path::new(A), 8)), 2);
        assert_eq!(bytes(settle(&mut f, A, 8)), 3);
    }

    #[test]
    fn changes_all_the_time_dont_keep_it_counting() {
        assert_eq!((REST, REST_TIMES), (Duration::from_secs(2), 5));
        let (mut f, n) = counting(Duration::from_secs(3600));
        settle(&mut f, A, 0);
        for listing in 1..50 {
            f.poll();
            f.get(Path::new(A), listing);
        }
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn what_isnt_on_screen_any_more_is_called_off() {
        let stopped = Arc::new(AtomicUsize::new(0));
        let n = stopped.clone();
        let count = move |_: &Path, off: &AtomicBool| {
            let until = Instant::now() + Duration::from_secs(20);
            while !off.load(Ordering::SeqCst) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(2));
            }
            n.fetch_add(1, Ordering::SeqCst);
            Some(Total { bytes: 99, unread: 0 })
        };
        let mut f = FolderTotals::with(count, Duration::ZERO, Default::default());
        f.get(Path::new(A), 0);
        assert!(f.slots[Path::new(A)].going.is_some(), "counted from the first frame");
        f.poll();
        f.get(Path::new(A), 0);
        assert_eq!(stopped.load(Ordering::SeqCst), 0, "it's shown");
        f.poll();
        f.poll();
        let t = Instant::now();
        while stopped.load(Ordering::SeqCst) == 0 {
            assert!(t.elapsed() < Duration::from_secs(10), "not called off");
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(50));
        f.poll();
        assert_eq!(f.slots[Path::new(A)].total, None, "half a count is none");
    }

    #[test]
    fn a_count_that_crashed_or_never_began_isnt_going() {
        let mut f = FolderTotals::with(|_, _| panic!("a test's crash"), Duration::ZERO, Default::default());
        assert_eq!(settle(&mut f, A, 0), Some(None));
        let (mut f, _) = counting(Duration::ZERO);
        crate::saver::tests::NO_THREADS.set(true);
        assert_eq!(f.get(Path::new(A), 0), None);
        crate::saver::tests::NO_THREADS.set(false);
        assert!(settle(&mut f, A, 0).is_some(), "the next frame tries again");
    }

    #[test]
    fn what_couldnt_be_read_is_said() {
        let t = |bytes, unread| Some(Some(Total { bytes, unread }));
        assert_eq!(label(None), "working it out…");
        assert_eq!(label(Some(None)), "couldn't be read");
        assert_eq!(label(t(0, 0)), human_size(0));
        assert_eq!(label(t(2048, 1)), format!("{}, without 1 folder that couldn't be read", human_size(2048)));
        assert_eq!(label(t(2048, 2)), format!("{}, without 2 folders that couldn't be read", human_size(2048)));
        let d = std::env::temp_dir().join(format!("trees-total-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("in/deep")).unwrap();
        std::fs::write(d.join("a"), [0; 10]).unwrap();
        std::fs::write(d.join("in/deep/b"), [0; 5]).unwrap();
        let go = AtomicBool::new(false);
        assert_eq!(count(&d, &go), Some(Total { bytes: 15, unread: 0 }));
        assert_eq!(count(&d.join("no"), &go), None);
        #[cfg(windows)]
        {
            let link = d.with_extension("link");
            let _ = std::fs::remove_dir(&link);
            assert!(std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&d).output().unwrap().status.success());
            assert_eq!(std::fs::read_dir(&link).unwrap().count(), std::fs::read_dir(&d).unwrap().count());
            assert_eq!(count(&link, &go), Some(Total::default()), "a link isn't followed");
            std::fs::remove_dir(&link).unwrap();
        }
        #[cfg(windows)]
        {
            let icacls = |args: &[&str]| assert!(std::process::Command::new("icacls").arg(d.join("in/deep")).args(args).output().unwrap().status.success());
            icacls(&["/deny", "*S-1-1-0:(RD)"]);
            let t = count(&d, &go);
            icacls(&["/remove:d", "*S-1-1-0"]);
            assert_eq!(t, Some(Total { bytes: 10, unread: 1 }));
        }
        go.store(true, Ordering::Relaxed);
        assert_eq!(count(&d, &go), None);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
