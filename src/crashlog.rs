//! `crash.log` in the config folder: evidence for the next crash or hang.
//!
//! - A panic hook writes the message, where it happened, a backtrace, the
//!   version and what the app was showing.
//! - A watchdog thread notices when one UI frame has been running for more
//!   than [`STALL_AFTER`] (Windows calls the app hung at about 5 s) and writes a
//!   note with what the app was showing and what the native menu was doing. It
//!   can't capture the UI thread's stack, so the note names the view, the tab
//!   and the menu phase instead. A second line says how long the frame took
//!   once it ends.
//!
//! The UI thread only stores a timestamp and, a few times a second, a short
//! state string; the watchdog does all the writing (BUGS-wed #8).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A frame running this long gets a note in crash.log.
pub const STALL_AFTER: Duration = Duration::from_secs(5);

static LOG: OnceLock<PathBuf> = OnceLock::new();
static TIMES: Mutex<Times> = Mutex::new(Times::NONE);
/// What the app is showing: view, tab, item counts (set by the UI thread).
static STATE: Mutex<String> = Mutex::new(String::new());

/// What the shell's right-click menu or drag and drop is doing (the prime
/// hang suspects).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuPhase {
    None,
    /// Parsing paths, binding folders, QueryContextMenu (shell extensions load).
    Building,
    /// TrackPopupMenu's modal loop: the user is reading the menu (messages pump).
    Open,
    /// InvokeCommand: an extension runs the chosen verb.
    Invoking,
    /// Windows' drag and drop loop: the user is dragging files out.
    Dragging,
}

impl MenuPhase {
    /// The frame lasts as long as the person takes: no stall.
    fn waits_for_person(self) -> bool {
        matches!(self, MenuPhase::Open | MenuPhase::Dragging)
    }
}

/// The running frame and what it waits for. Kept together behind one lock, so
/// the watchdog never sees a menu closed whose time isn't counted yet.
#[derive(Clone, Copy)]
struct Times {
    /// When the frame started (unix ms), 0 between frames.
    start: u64,
    phase: MenuPhase,
    /// How long this frame has waited for the person (a menu open, a drag
    /// under way), in ms, and since when it does now (unix ms, 0 = it doesn't).
    waited: u64,
    waiting_since: u64,
}

impl Times {
    const NONE: Times = Times { start: 0, phase: MenuPhase::None, waited: 0, waiting_since: 0 };

    fn begin(&mut self, now: u64) {
        self.start = now;
        self.waited = 0;
    }

    fn set_phase(&mut self, p: MenuPhase, now: u64) {
        if self.waiting_since != 0 {
            self.waited += now.saturating_sub(self.waiting_since);
        }
        self.phase = p;
        self.waiting_since = if p.waits_for_person() { now } else { 0 };
    }

    /// How long the frame has kept the app from answering: all of it but the
    /// time spent waiting for the person.
    fn stalled(&self, now: u64) -> u64 {
        let waiting = if self.waiting_since == 0 { 0 } else { now.saturating_sub(self.waiting_since.max(self.start)) };
        now.saturating_sub(self.start).saturating_sub(self.waited).saturating_sub(waiting)
    }

    /// How long the frame has run, if that's a stall to note now.
    fn to_note(&self, now: u64, after: Duration, noted: u64) -> Option<u64> {
        // In the shell menu's and the drag's modal loops the window keeps
        // pumping messages (not a hang); that time doesn't count.
        let ran = self.stalled(now);
        (self.start != 0 && self.start != noted && ran >= after.as_millis() as u64 && !self.phase.waits_for_person()).then_some(ran)
    }
}

/// Never held for longer than it takes to copy or change a few numbers.
fn times() -> std::sync::MutexGuard<'static, Times> {
    TIMES.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn set_menu_phase(p: MenuPhase) {
    let now = now_ms();
    times().set_phase(p, now);
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Local-ish wall clock for log lines (UTC, ISO-like; no tz database here).
fn stamp() -> String {
    let s = now_ms() / 1000;
    let (days, rem) = (s / 86_400, s % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn append(path: &Path, text: &str) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(text.as_bytes());
    }
}

fn header(what: &str) -> String {
    let state = STATE.lock().map(|s| s.clone()).unwrap_or_default();
    let phase = times().phase;
    format!(
        "\n=== {what} at {} ===\ntrees {} ({} {})\nshowing: {}\nnative menu or drag: {:?}\n",
        stamp(),
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        if state.is_empty() { "(nothing yet)" } else { &state },
        phase
    )
}

/// Install the panic hook and start the watchdog, logging to `dir/crash.log`.
pub fn install(dir: &Path) {
    let path = dir.join("crash.log");
    if LOG.set(path.clone()).is_err() {
        return;
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        let msg = info.payload().downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| info.payload().downcast_ref::<String>().cloned()).unwrap_or_else(|| "(no message)".into());
        let loc = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())).unwrap_or_default();
        let bt = std::backtrace::Backtrace::force_capture();
        append(&path, &format!("{}thread '{thread}' panicked at {loc}:\n{msg}\nbacktrace:\n{bt}\n", header("panic")));
        prev(info);
    }));
    let log = dir.join("crash.log");
    let _ = std::thread::Builder::new().name("ui-watchdog".into()).spawn(move || watchdog(&log, STALL_AFTER, Duration::from_millis(500)));
}

/// Check the running frame every `tick`; note a frame older than `after`, once.
fn watchdog(log: &Path, after: Duration, tick: Duration) {
    let mut noted: u64 = 0;
    loop {
        std::thread::sleep(tick);
        let t = *times();
        if let Some(ran) = t.to_note(now_ms(), after, noted) {
            noted = t.start;
            append(log, &format!("{}UI frame has been running for {:.1} s (no stack: the UI thread is busy elsewhere)\n", header("UI stall"), ran as f64 / 1000.0));
        }
    }
}

/// Marks one UI frame; a frame that ran past [`STALL_AFTER`] is noted when it ends.
pub struct Frame(());

impl Frame {
    pub fn begin() -> Frame {
        let t = now_ms();
        times().begin(t);
        Frame(())
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        let now = now_ms();
        let took = {
            let mut t = times();
            let took = t.stalled(now);
            t.start = 0;
            took
        };
        if took >= STALL_AFTER.as_millis() as u64 {
            if let Some(p) = LOG.get() {
                append(p, &format!("{}that frame took {:.1} s in all\n", header("UI stall ended"), took as f64 / 1000.0));
            }
        }
    }
}

/// What the app is showing, for the notes above. Cheap; call a few times a second.
pub fn set_state(s: String) {
    if let Ok(mut st) = STATE.lock() {
        *st = s;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_is_a_date() {
        let s = stamp();
        assert_eq!(s.len(), "2026-12-18 01:02:03 UTC".len(), "{s}");
        assert!(s.starts_with("20"));
    }

    const AFTER: Duration = Duration::from_secs(5);

    fn frame(start: u64) -> Times {
        let mut t = Times::NONE;
        t.begin(start);
        t
    }

    #[test]
    fn a_long_frame_is_noted_once_from_five_seconds_on() {
        assert_eq!(STALL_AFTER, AFTER);
        let t = frame(1000);
        assert_eq!(t.to_note(5999, AFTER, 0), None);
        assert_eq!(t.to_note(6000, AFTER, 0), Some(5000));
        assert_eq!(t.to_note(60_000, AFTER, 1000), None, "noted already");
        assert_eq!(t.to_note(60_000, AFTER, 500), Some(59_000), "that was another frame");
        assert_eq!(Times::NONE.to_note(60_000, AFTER, 1000), None, "no frame running");
    }

    #[test]
    fn an_open_menu_or_a_drag_is_no_stall_but_slow_work_after_it_is() {
        for p in [MenuPhase::Open, MenuPhase::Dragging] {
            let mut t = frame(1000);
            t.set_phase(p, 1100);
            assert_eq!(t.to_note(90_000, AFTER, 0), None, "{p:?}");
            assert_eq!(t.stalled(90_000), 100, "{p:?}");
            t.set_phase(MenuPhase::Invoking, 90_000);
            assert_eq!(t.to_note(90_000, AFTER, 0), None, "{p:?}, just closed");
            assert_eq!(t.to_note(94_899, AFTER, 0), None, "{p:?}");
            assert_eq!(t.to_note(94_900, AFTER, 0), Some(5000), "{p:?}, and then slow");
            // The next frame starts from nothing.
            t.set_phase(MenuPhase::None, 95_000);
            t.begin(95_000);
            assert_eq!(t.stalled(96_000), 1000, "{p:?}");
        }
        // Work before the menu opens counts, also while it's being built.
        let mut t = frame(1000);
        t.set_phase(MenuPhase::Building, 1000);
        assert_eq!(t.to_note(6000, AFTER, 0), Some(5000));
        // A drag right after a menu: both count as waiting.
        let mut t = frame(1000);
        t.set_phase(MenuPhase::Open, 1000);
        t.set_phase(MenuPhase::Dragging, 20_000);
        t.set_phase(MenuPhase::None, 50_000);
        assert_eq!(t.stalled(50_100), 100);
    }

    /// Frames and phases are the process's own: one test at a time.
    static ONE: Mutex<()> = Mutex::new(());

    /// The watchdog may look at any moment, also just as a menu closes.
    #[test]
    fn a_menu_is_never_seen_closed_with_its_time_not_counted() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let done = std::sync::atomic::AtomicBool::new(false);
        let (looks, wrong) = std::thread::scope(|s| {
            let watch = s.spawn(|| {
                let (mut looks, mut wrong) = (0u64, 0u64);
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let t = *times();
                    looks += 1;
                    wrong += u64::from(t.to_note(now_ms(), AFTER, 0).is_some());
                }
                (looks, wrong)
            });
            for _ in 0..200_000 {
                // A menu that has been open for ten minutes, in a frame as old.
                let long_ago = now_ms() - 600_000;
                *times() = Times { start: long_ago, phase: MenuPhase::Open, waited: 0, waiting_since: long_ago };
                set_menu_phase(MenuPhase::None);
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            watch.join().unwrap()
        });
        *times() = Times::NONE;
        assert!(looks > 1000, "hardly looked: {looks}");
        assert_eq!(wrong, 0, "of {looks}");
    }

    #[test]
    fn watchdog_notes_a_long_frame_once() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let d = std::env::temp_dir().join(format!("trees-crashlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let log = d.join("crash.log");
        let l = log.clone();
        std::thread::spawn(move || watchdog(&l, Duration::from_millis(100), Duration::from_millis(20)));
        set_state("view Files, tab 'All videos'".into());
        set_menu_phase(MenuPhase::Invoking);
        let f = Frame::begin();
        // A busy PC can keep the watchdog waiting: give it time to notice,
        // then time to (wrongly) notice again.
        let read = || std::fs::read_to_string(&log).unwrap_or_default();
        let t = std::time::Instant::now();
        while !read().contains("All videos") && t.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        drop(f);
        set_menu_phase(MenuPhase::None);
        let text = read();
        assert_eq!(text.matches("=== UI stall at").count(), 1, "{text}");
        assert!(text.contains("All videos") && text.contains("native menu or drag: Invoking"), "{text}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
