//! Online-only files (OneDrive Files On-Demand and the like): looking at one
//! must never download it. Listings carry the mark (`Entry::cloud`); the
//! players, which open a file by themselves, ask here first, and the disk is
//! only touched on a worker.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use eframe::egui;

/// The note shown where a preview would be.
pub const NOTE: &str = "Online only";
pub const NOTE_MORE: &str = "It's in the cloud, not on this PC. Opening it downloads it.";

/// The same for a link to another computer.
pub const NOTE_LINK: &str = "On another computer";
pub const NOTE_LINK_MORE: &str = "This is a link to another computer. Opening it connects to that computer.";

/// `path` is only in the cloud, going by its attributes now (one metadata
/// read, which downloads nothing), or a link to another computer, which isn't
/// contacted. Not on the UI thread.
pub fn online_only(path: &Path) -> bool {
    crate::links::is_one_away(path) || std::fs::metadata(path).is_ok_and(|m| crate::fileops::is_cloud_only(&m))
}

const PENDING: u8 = 0;
const LOCAL: u8 = 1;
const CLOUD: u8 = 2;

/// One file's answer, looked up on a worker and kept until another is asked for.
#[derive(Default)]
pub struct CloudCheck {
    slot: Option<(PathBuf, bool, Arc<AtomicU8>)>,
}

impl CloudCheck {
    /// Is `path` online only? None until the worker has looked. `listed` is
    /// what the listing said: when that changes the file is looked at again.
    pub fn ask(&mut self, path: &Path, listed: bool, ctx: &egui::Context) -> Option<bool> {
        if !self.slot.as_ref().is_some_and(|(p, l, _)| p == path && *l == listed) {
            let answer = Arc::new(AtomicU8::new(PENDING));
            let (p, a, c) = (path.to_path_buf(), answer.clone(), ctx.clone());
            std::thread::spawn(move || {
                a.store(if online_only(&p) { CLOUD } else { LOCAL }, Ordering::Release);
                c.request_repaint();
            });
            self.slot = Some((path.to_path_buf(), listed, answer));
        }
        match self.slot.as_ref()?.2.load(Ordering::Acquire) {
            PENDING => None,
            v => Some(v == CLOUD),
        }
    }

    /// Forget the answer: the next `ask` looks again.
    pub fn reset(&mut self) {
        self.slot = None;
    }
}

/// Give a file the OFFLINE attribute, or take it away: one of the marks of an
/// online-only file, and one any program can set.
#[cfg(all(test, windows))]
pub fn mark_for_test(path: &Path, on: bool) {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_OFFLINE};
    let a = if on { FILE_ATTRIBUTE_OFFLINE } else { FILE_ATTRIBUTE_NORMAL };
    unsafe { SetFileAttributesW(&HSTRING::from(path.as_os_str()), a) }.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn the_check_follows_the_file() {
        let d = std::env::temp_dir().join(format!("trees-cloudcheck-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("clip.mp4");
        std::fs::write(&f, "x").unwrap();
        mark_for_test(&f, true);
        let ctx = egui::Context::default();
        let mut c = CloudCheck::default();
        let wait = |c: &mut CloudCheck, listed: bool| loop {
            if let Some(v) = c.ask(&f, listed, &ctx) {
                break v;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        assert!(wait(&mut c, true));
        mark_for_test(&f, false);
        assert!(wait(&mut c, true), "kept while nothing changed");
        assert!(!wait(&mut c, false), "the listing changed: looked at again");
        mark_for_test(&f, true);
        c.reset();
        assert!(wait(&mut c, false));
        assert!(!online_only(&d.join("missing.mp4")));
        let _ = std::fs::remove_dir_all(&d);
    }
}
