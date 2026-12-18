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

/// What the shell's right-click menu is doing (the prime hang suspect).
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
}

pub fn set_menu_phase(p: MenuPhase) {
    MENU.store(p as u8, Ordering::Relaxed);
}

fn menu_phase() -> MenuPhase {
    match MENU.load(Ordering::Relaxed) {
        1 => MenuPhase::Building,
        2 => MenuPhase::Open,
        3 => MenuPhase::Invoking,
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
        "\n=== {what} at {} ===\ntrees {} ({} {})\nshowing: {}\nnative menu: {:?}\n",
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
        let ran = now_ms().saturating_sub(start);
        // In the shell menu's modal loop the window keeps pumping messages
        // (not a hang); the user is just reading the menu.
        if ran >= after.as_millis() as u64 && menu_phase() != MenuPhase::Open {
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
        FRAME_START.store(t, Ordering::Release);
        Frame(t)
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        FRAME_START.store(0, Ordering::Release);
        let took = now_ms().saturating_sub(self.0);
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

    #[test]
    fn watchdog_notes_a_long_frame_once() {
        let d = std::env::temp_dir().join(format!("trees-crashlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let log = d.join("crash.log");
        let l = log.clone();
        std::thread::spawn(move || watchdog(&l, Duration::from_millis(100), Duration::from_millis(20)));
        set_state("view Files, tab 'All videos'".into());
        let f = Frame::begin();
        std::thread::sleep(Duration::from_millis(400));
        drop(f);
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(text.matches("=== UI stall at").count(), 1, "{text}");
        assert!(text.contains("All videos"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
