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
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A frame running this long gets a note in crash.log.
pub const STALL_AFTER: Duration = Duration::from_secs(5);

static LOG: OnceLock<PathBuf> = OnceLock::new();
/// When the running frame started (unix ms), 0 between frames.
static FRAME_START: AtomicU64 = AtomicU64::new(0);
/// What the app is showing: view, tab, item counts (set by the UI thread).
static STATE: Mutex<String> = Mutex::new(String::new());
static MENU: AtomicU8 = AtomicU8::new(0);
/// How long this frame has waited for the person (a menu open, a drag under
/// way), in ms, and since when it does now (unix ms, 0 = it doesn't).
static WAITED: AtomicU64 = AtomicU64::new(0);
static WAITING_SINCE: AtomicU64 = AtomicU64::new(0);

/// What the shell's right-click menu or drag and drop is doing (the prime
/// hang suspects).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MenuPhase {
    None = 0,
    /// Parsing paths, binding folders, QueryContextMenu (shell extensions load).
    Building = 1,
    /// TrackPopupMenu's modal loop: the user is reading the menu (messages pump).
    Open = 2,
    /// InvokeCommand: an extension runs the chosen verb.
    Invoking = 3,
    /// Windows' drag and drop loop: the user is dragging files out.
    Dragging = 4,
}

impl MenuPhase {
    /// The frame lasts as long as the person takes: no stall.
    fn waits_for_person(self) -> bool {
        matches!(self, MenuPhase::Open | MenuPhase::Dragging)
    }
}

pub fn set_menu_phase(p: MenuPhase) {
    MENU.store(p as u8, Ordering::Relaxed);
    let since = WAITING_SINCE.swap(if p.waits_for_person() { now_ms() } else { 0 }, Ordering::AcqRel);
    if since != 0 {
        WAITED.fetch_add(now_ms().saturating_sub(since), Ordering::AcqRel);
    }
}

/// How long a frame that started at `start` has kept the app from answering,
/// at `now`: all of it but the time spent waiting for the person.
fn stalled(start: u64, now: u64, waited: u64, waiting_since: u64) -> u64 {
    let waiting = if waiting_since == 0 { 0 } else { now.saturating_sub(waiting_since.max(start)) };
    now.saturating_sub(start).saturating_sub(waited).saturating_sub(waiting)
}

fn stalled_now(start: u64) -> u64 {
    stalled(start, now_ms(), WAITED.load(Ordering::Acquire), WAITING_SINCE.load(Ordering::Acquire))
}

fn menu_phase() -> MenuPhase {
    match MENU.load(Ordering::Relaxed) {
        1 => MenuPhase::Building,
        2 => MenuPhase::Open,
        3 => MenuPhase::Invoking,
        4 => MenuPhase::Dragging,
        _ => MenuPhase::None,
    }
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
    format!(
        "\n=== {what} at {} ===\ntrees {} ({} {})\nshowing: {}\nnative menu or drag: {:?}\n",
        stamp(),
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        if state.is_empty() { "(nothing yet)" } else { &state },
        menu_phase()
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
        let start = FRAME_START.load(Ordering::Acquire);
        if start == 0 || start == noted {
            continue;
        }
        // In the shell menu's and the drag's modal loops the window keeps
        // pumping messages (not a hang); that time doesn't count.
        let ran = stalled_now(start);
        if ran >= after.as_millis() as u64 && !menu_phase().waits_for_person() {
            noted = start;
            append(log, &format!("{}UI frame has been running for {:.1} s (no stack: the UI thread is busy elsewhere)\n", header("UI stall"), ran as f64 / 1000.0));
        }
    }
}

/// Marks one UI frame; a frame that ran past [`STALL_AFTER`] is noted when it ends.
pub struct Frame(u64);

impl Frame {
    pub fn begin() -> Frame {
        let t = now_ms();
        WAITED.store(0, Ordering::Release);
        FRAME_START.store(t, Ordering::Release);
        Frame(t)
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        FRAME_START.store(0, Ordering::Release);
        let took = stalled_now(self.0);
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

    /// Frames and phases are the process's own: one test at a time.
    static ONE: Mutex<()> = Mutex::new(());

    #[test]
    fn time_spent_waiting_for_the_person_is_no_stall() {
        assert_eq!(stalled(1000, 9000, 0, 0), 8000);
        assert_eq!(stalled(1000, 9000, 0, 1500), 500, "a menu open since 1500");
        assert_eq!(stalled(1000, 9000, 7000, 0), 1000, "and closed again");
        assert_eq!(stalled(1000, 9000, 9999, 1), 0);
        assert!(MenuPhase::Open.waits_for_person() && MenuPhase::Dragging.waits_for_person());
        assert!(!MenuPhase::Invoking.waits_for_person() && !MenuPhase::Building.waits_for_person());
    }

    #[test]
    fn an_open_menu_or_a_drag_is_not_logged_but_slow_work_after_it_is() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let d = std::env::temp_dir().join(format!("trees-crashlog-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let log = d.join("crash.log");
        let l = log.clone();
        std::thread::spawn(move || watchdog(&l, Duration::from_millis(300), Duration::from_millis(20)));
        let read = || std::fs::read_to_string(&log).unwrap_or_default();
        for p in [MenuPhase::Open, MenuPhase::Dragging] {
            let f = Frame::begin();
            set_menu_phase(p);
            std::thread::sleep(Duration::from_millis(700));
            assert!(stalled_now(f.0) < 200);
            set_menu_phase(MenuPhase::None);
            std::thread::sleep(Duration::from_millis(60));
            drop(f);
            assert_eq!(read(), "", "{p:?}");
        }
        let f = Frame::begin();
        set_menu_phase(MenuPhase::Open);
        std::thread::sleep(Duration::from_millis(200));
        set_menu_phase(MenuPhase::Invoking);
        // A busy PC can keep the watchdog waiting: give it time to notice.
        let t = std::time::Instant::now();
        while !read().contains("Invoking") && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        set_menu_phase(MenuPhase::None);
        drop(f);
        assert!(read().contains("native menu or drag: Invoking"), "{}", read());
        let _ = std::fs::remove_dir_all(&d);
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
        let f = Frame::begin();
        // A busy PC can keep the watchdog waiting: give it time to notice,
        // then time to (wrongly) notice again.
        let read = || std::fs::read_to_string(&log).unwrap_or_default();
        let t = std::time::Instant::now();
        while !read().contains("All videos") && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        drop(f);
        let text = read();
        assert_eq!(text.matches("=== UI stall at").count(), 1, "{text}");
        assert!(text.contains("All videos"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
