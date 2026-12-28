//! Folder-open benchmarks (docs/perf-design.md). Test-only: nothing here
//! ships in trees.exe.
//!
//! ```text
//! cargo test --release perfbench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Fixtures are made once under `TREES_BENCH_ROOT` (default: the temp
//! folder) as `trees-bench/<n>` and reused, so timings are warm-cache: the
//! second open of a folder, which is what you feel most of the time. Delete
//! `trees-bench` to start over.
//!
//! What's measured, per folder size:
//! - `list`: reading the folder (`entries::list_dir`, a worker thread in the app)
//! - `ui`: the longest single `Tab::poll` call, i.e. how long the window
//!   stops drawing when the listing lands (sort, diff, filter, selection)
//! - `open`: `Tab::reload` until the listing is on screen-ready (`poll` returned true)
//! - `heap`: bytes the listing keeps allocated (counted by the test allocator)

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use crate::entries::{self, Entry, Sort, SortKey};
use crate::tab::{Location, Tab};

/// Counts live heap bytes, so a test can say what a listing costs in memory.
pub struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            LIVE.fetch_add(l.size() as isize, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size() as isize, Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            LIVE.fetch_add(new as isize - l.size() as isize, Ordering::Relaxed);
        }
        q
    }
}

pub fn live_bytes() -> isize {
    LIVE.load(Ordering::Relaxed)
}

/// A realistic mix of names: episodes, camera photos, numbered documents,
/// mixed case and digit runs (what natural sort has to work through), and
/// one folder in fifty.
pub fn fixture_name(i: usize) -> (String, bool) {
    match i % 50 {
        0 => (format!("Season {} extras {i}", i % 9), true),
        n if n < 15 => (format!("Show Name S{:02}E{:02} - Episode {i}.mkv", i % 12, i % 24), false),
        n if n < 30 => (format!("IMG_2024{:02}{:02}_{:06}.jpg", 1 + i % 12, 1 + i % 28, i), false),
        n if n < 40 => (format!("report {i} final v{}.docx", i % 7), false),
        _ => (format!("notes-{:x}.txt", i.wrapping_mul(2654435761)), false),
    }
}

/// A folder of `n` empty entries, made once and reused.
pub fn fixture(n: usize) -> PathBuf {
    let root = std::env::var_os("TREES_BENCH_ROOT").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let dir = root.join("trees-bench").join(n.to_string());
    let done = root.join("trees-bench").join(format!("{n}.done"));
    if !done.exists() {
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..n {
            let (name, is_dir) = fixture_name(i);
            let p = dir.join(name);
            if is_dir {
                std::fs::create_dir(&p).unwrap();
            } else {
                std::fs::write(&p, b"").unwrap();
            }
        }
        std::fs::write(&done, b"").unwrap();
    }
    dir
}

/// In-memory entries for sort/merge benches (no disk).
pub fn fake_entries(n: usize) -> Vec<Entry> {
    let base = Path::new("/bench");
    (0..n)
        .map(|i| {
            let (name, is_dir) = fixture_name(i);
            let ext = if is_dir { String::new() } else { entries::ext_of(&name) };
            Entry {
                path: base.join(&name),
                kind: entries::kind_of(&ext, is_dir),
                name,
                is_dir,
                size: (i as u64).wrapping_mul(7919) % 5_000_000,
                modified: Some(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + (i as u64 * 37) % 9_000_000)),
                created: None,
                hidden: false,
                readonly: false,
                is_link: false,
                cloud: false,
                ext,
            }
        })
        .collect()
}

pub struct Open {
    pub open: Duration,
    pub ui_max: Duration,
    pub ui_total: Duration,
    pub count: usize,
}

/// Open `dir` in a tab the way the app does and time it.
pub fn open_in_tab(tab: &mut Tab, ctx: &eframe::egui::Context, dir: &Path, reload: bool) -> Open {
    let sort = Sort::default();
    let t0 = Instant::now();
    if reload {
        tab.reload(ctx);
    } else {
        tab.go(Location::Folder(dir.to_path_buf()), ctx);
    }
    let (mut ui_max, mut ui_total) = (Duration::ZERO, Duration::ZERO);
    loop {
        let t = Instant::now();
        let changed = tab.poll(ctx, sort, false, 0.0);
        let d = t.elapsed();
        ui_max = ui_max.max(d);
        ui_total += d;
        if changed && tab.loading.is_none() {
            break;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    Open { open: t0.elapsed(), ui_max, ui_total, count: tab.visible.len() }
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1000.0)
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNS: usize = 5;

    #[test]
    fn fixture_names_cover_folders_and_files() {
        let names: Vec<(String, bool)> = (0..100).map(fixture_name).collect();
        assert_eq!(names.iter().filter(|n| n.1).count(), 2);
        let mut uniq: Vec<&String> = names.iter().map(|n| &n.0).collect();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), 100, "names are unique");
    }

    /// The headline numbers: open a 10k and a 100k folder in a tab.
    #[test]
    #[ignore]
    fn perfbench_folder_open() {
        let ctx = eframe::egui::Context::default();
        println!("Entry is {} bytes inline", std::mem::size_of::<Entry>());
        for n in [10_000, 100_000] {
            let dir = fixture(n);
            // list_dir alone (the worker's part).
            let mut list = Vec::new();
            for _ in 0..RUNS {
                let t = Instant::now();
                let v = entries::list_dir(&dir).unwrap();
                list.push(t.elapsed());
                assert_eq!(v.len(), n);
            }
            // The portable std::fs::read_dir path, for comparison.
            let mut list_std = Vec::new();
            for _ in 0..RUNS {
                let t = Instant::now();
                assert_eq!(entries::list_dir_std(&dir).unwrap().len(), n);
                list_std.push(t.elapsed());
            }
            // Memory the listing keeps (measured before any tab work, whose
            // big listings are freed on background threads).
            let before = live_bytes();
            let v = entries::list_dir(&dir).unwrap();
            let heap = live_bytes() - before;
            drop(v);
            // A fresh tab opening the folder (first open in this tab).
            let mut opens = Vec::new();
            let mut ui = Vec::new();
            for _ in 0..RUNS {
                let mut tab = Tab::new(Location::Computer);
                let o = open_in_tab(&mut tab, &ctx, &dir, false);
                assert_eq!(o.count, n);
                opens.push(o.open);
                ui.push(o.ui_max);
            }
            // The watcher's reload of the same folder (diffs against the old listing).
            let mut tab = Tab::new(Location::Computer);
            open_in_tab(&mut tab, &ctx, &dir, false);
            let mut re_ui = Vec::new();
            for _ in 0..RUNS {
                re_ui.push(open_in_tab(&mut tab, &ctx, &dir, true).ui_max);
            }
            println!(
                "{n:>7} files: list {} (std {})  open {}  ui-block {} (reload {})  heap {:.1} MB ({} B/entry)",
                ms(median(list)),
                ms(median(list_std)),
                ms(median(opens)),
                ms(median(ui)),
                ms(median(re_ui)),
                heap as f64 / 1e6,
                heap / n as isize
            );
        }
    }

    /// Sorting alone, per key, on 100k in-memory entries.
    #[test]
    #[ignore]
    fn perfbench_sort() {
        let base = fake_entries(100_000);
        for key in [SortKey::Name, SortKey::Modified, SortKey::Type, SortKey::Size] {
            let mut times = Vec::new();
            for _ in 0..RUNS {
                let mut v = base.clone();
                let t = Instant::now();
                entries::sort_entries(&mut v, Sort { key, descending: false, folders_first: true });
                times.push(t.elapsed());
            }
            println!("sort 100k by {key:?}: {}", ms(median(times)));
        }
    }

    /// Search results arriving in batches of 1,000 (up to 100k): the
    /// total and worst time `poll` spends merging them on the UI thread.
    #[test]
    #[ignore]
    fn perfbench_search_batches() {
        use std::sync::atomic::{AtomicBool, AtomicU64};
        use std::sync::Arc;
        let ctx = eframe::egui::Context::default();
        let all = fake_entries(100_000);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut tab = Tab::new(Location::Computer);
        tab.search = Some(crate::tab::Search {
            query: "bench".into(),
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            done: Arc::new(AtomicBool::new(false)),
            scanned: Arc::new(AtomicU64::new(0)),
            took_ms: Arc::new(AtomicU64::new(0)),
            capped: Arc::new(AtomicBool::new(false)),
            library: None,
            listing: false,
            origin: Some(PathBuf::from("/bench")),
            everywhere: false,
        });
        let (mut worst, mut total) = (Duration::ZERO, Duration::ZERO);
        for chunk in all.chunks(1000) {
            tx.send(chunk.to_vec()).unwrap();
            let t = Instant::now();
            tab.poll(&ctx, Sort::default(), false, 0.0);
            let d = t.elapsed();
            worst = worst.max(d);
            total += d;
        }
        assert_eq!(tab.visible.len(), 100_000);
        println!("search 100k results in 100 batches: ui total {}  worst batch {}", ms(total), ms(worst));
    }
}
