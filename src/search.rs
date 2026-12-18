//! Fast name search.
//!
//! A search walks folders on many threads at once (disk reads overlap, so an
//! SSD answers far faster than one folder at a time), and keeps every name it
//! saw in memory. The next search over the same place filters that list
//! instead of touching the disk: typing in "Search This PC" a second time is
//! instant. A search that starts while a walk is still running reads the
//! walk's results as they come in rather than starting a second one.
//!
//! Lists older than a minute are refreshed in the background (the old one
//! keeps answering until the new one is complete); files deleted since are
//! dropped when results are shown, files added show up after the refresh.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;
use rayon::prelude::*;

use crate::entries::{self, Entry};
use crate::query::{self, Query};

/// More than this many results stops the search (the list stays usable).
pub const MAX_RESULTS: usize = 50_000;
/// A finished list this old is refreshed in the background on the next search.
const REFRESH_AFTER: Duration = Duration::from_secs(60);
/// Walk threads: reading folders waits on the disk, not the CPU, so more
/// threads than cores keeps an SSD's queue full.
const WALK_THREADS: usize = 16;

/// One folder's contents as the walk saw them.
pub struct Chunk {
    pub dir: PathBuf,
    pub items: Vec<Item>,
}

pub struct Item {
    pub name: Box<str>,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub is_dir: bool,
    pub hidden: bool,
    pub readonly: bool,
    pub is_link: bool,
}

/// A walk of some folders, running or finished.
pub struct Walk {
    pub roots: Vec<PathBuf>,
    pub chunks: Mutex<Vec<Arc<Chunk>>>,
    pub done: AtomicBool,
    pub scanned: Arc<AtomicU64>,
    pub started: Instant,
    pub finished: Mutex<Option<Instant>>,
    /// The cache moved on to another walk; stop reading the disk once no
    /// search is using this one either.
    superseded: AtomicBool,
    /// Searches reading this walk right now.
    users: AtomicUsize,
}

/// A search's hold on its walk (see `Walk::superseded`).
struct Using(Arc<Walk>);

impl Using {
    fn new(w: Arc<Walk>) -> Using {
        w.users.fetch_add(1, Ordering::AcqRel);
        Using(w)
    }
}

impl Drop for Using {
    fn drop(&mut self) {
        self.0.users.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Walk {
    fn start(roots: Vec<PathBuf>) -> Arc<Walk> {
        let w = Arc::new(Walk {
            roots,
            chunks: Mutex::new(Vec::new()),
            done: AtomicBool::new(false),
            scanned: Arc::new(AtomicU64::new(0)),
            started: Instant::now(),
            finished: Mutex::new(None),
            superseded: AtomicBool::new(false),
            users: AtomicUsize::new(0),
        });
        let w2 = w.clone();
        std::thread::spawn(move || {
            let walk = w2;
            let pool = rayon::ThreadPoolBuilder::new().num_threads(WALK_THREADS).build();
            let run = |s: &rayon::Scope<'_>| {
                for r in &walk.roots {
                    let (r, w) = (r.clone(), walk.clone());
                    s.spawn(move |s| visit(s, w, r));
                }
            };
            match pool {
                Ok(p) => p.scope(run),
                Err(_) => rayon::scope(run),
            }
            *walk.finished.lock().unwrap() = Some(Instant::now());
            walk.done.store(true, Ordering::Release);
        });
        w
    }

    fn covers(&self, dir: &Path) -> bool {
        self.roots.iter().any(|r| dir.starts_with(r))
    }

    /// Nothing wants the rest of this walk.
    fn abandoned(&self) -> bool {
        self.superseded.load(Ordering::Acquire) && self.users.load(Ordering::Acquire) == 0
    }

    fn supersede(&self) {
        self.superseded.store(true, Ordering::Release);
    }

    fn stale(&self) -> bool {
        self.finished.lock().unwrap().is_some_and(|t| t.elapsed() > REFRESH_AFTER)
    }
}

fn visit(s: &rayon::Scope<'_>, walk: Arc<Walk>, dir: PathBuf) {
    if walk.abandoned() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let mut items = Vec::new();
    for de in rd.flatten() {
        let Ok(ft) = de.file_type() else { continue };
        let name = de.file_name().to_string_lossy().into_owned();
        let is_link = ft.is_symlink();
        let is_dir = ft.is_dir();
        if is_dir && !is_link && !skip_dir(&dir, &name) {
            let (p, w) = (de.path(), walk.clone());
            s.spawn(move |s| visit(s, w, p));
        }
        // On Windows this comes from the folder listing itself (no extra open).
        let meta = de.metadata().ok();
        let e = meta.as_ref().map(|m| Entry::from_meta(PathBuf::new(), name.clone(), m, is_link));
        items.push(Item {
            size: e.as_ref().map_or(0, |e| e.size),
            modified: e.as_ref().and_then(|e| e.modified),
            hidden: e.as_ref().is_some_and(|e| e.hidden),
            readonly: e.as_ref().is_some_and(|e| e.readonly),
            name: name.into_boxed_str(),
            is_dir,
            is_link,
        });
    }
    walk.scanned.fetch_add(items.len() as u64, Ordering::Relaxed);
    walk.chunks.lock().unwrap().push(Arc::new(Chunk { dir, items }));
}

/// Folders a name search never needs to enter.
fn skip_dir(parent: &Path, name: &str) -> bool {
    if cfg!(windows) {
        return matches!(name, "$Recycle.Bin" | "System Volume Information" | "$WinREAgent" | "Config.Msi");
    }
    parent == Path::new("/") && matches!(name, "proc" | "sys" | "dev" | "run" | "snap" | "tmp")
}

/// The walk of every drive ("This PC") and the last walk of a single folder.
struct Cache {
    pc: Option<Arc<Walk>>,
    pc_next: Option<Arc<Walk>>,
    folder: Option<Arc<Walk>>,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache { pc: None, pc_next: None, folder: None });

/// Drop roots that sit inside another root (Linux mounts under `/`).
pub fn top_roots(mut roots: Vec<PathBuf>) -> Vec<PathBuf> {
    roots.sort();
    roots.dedup();
    let all = roots.clone();
    roots.retain(|r| !all.iter().any(|o| o != r && r.starts_with(o)));
    roots
}

/// The walk to answer a search of `roots` (every drive): the cached one,
/// a running one, or a new one. A stale finished walk still answers while
/// its replacement runs.
fn pc_walk(roots: &[PathBuf]) -> Arc<Walk> {
    let roots = top_roots(roots.to_vec());
    let mut c = CACHE.lock().unwrap();
    if let Some(n) = &c.pc_next {
        if n.done.load(Ordering::Acquire) {
            let next = c.pc_next.take();
            if let Some(old) = std::mem::replace(&mut c.pc, next) {
                old.supersede();
            }
        }
    }
    match &c.pc {
        Some(w) if w.roots == roots => {
            let w = w.clone();
            if w.stale() && c.pc_next.is_none() {
                c.pc_next = Some(Walk::start(roots));
            }
            w
        }
        _ => {
            let w = Walk::start(roots);
            for old in [c.pc.replace(w.clone()), c.pc_next.take()].into_iter().flatten() {
                old.supersede();
            }
            w
        }
    }
}

/// Start listing every drive ahead of a search (the search box got focus on
/// This PC), so the first search is fast too.
pub fn warm(roots: &[PathBuf]) {
    if !roots.is_empty() {
        let _ = pc_walk(roots);
    }
}

/// The walk to answer a search below `dir`: the drives' list if it covers
/// `dir`, else a fresh (or recent) walk of `dir` itself.
fn folder_walk(dir: &Path) -> Arc<Walk> {
    let mut c = CACHE.lock().unwrap();
    if let Some(w) = &c.pc {
        if w.covers(dir) && !w.stale() {
            return w.clone();
        }
    }
    if let Some(w) = &c.folder {
        if w.covers(dir) && (!w.done.load(Ordering::Acquire) || !w.stale()) {
            return w.clone();
        }
    }
    let w = Walk::start(vec![dir.to_path_buf()]);
    if let Some(old) = c.folder.replace(w.clone()) {
        old.supersede();
    }
    w
}

/// Files carrying a tag, a person or a star, looked up by the app before the
/// search starts. A folder in the set covers everything below it (folders
/// are tagged by path).
pub type LabelSet = Arc<std::collections::HashSet<PathBuf>>;

/// A search typed by the user, ready to test items against (see
/// `query.rs` for the filter tokens). Or a library: every file of one kind
/// (all videos...). Or every file below a folder (the whole subtree).
pub struct Matcher {
    q: Query,
    kind: Option<entries::Kind>,
    all_files: bool,
    /// Every set must hold the file (or a folder above it).
    labels: Vec<LabelSet>,
}

impl Matcher {
    pub fn new(query: &str) -> Matcher {
        Matcher::from_query(Query::parse(query, crate::folderinfo::now_secs()))
    }

    pub fn from_query(q: Query) -> Matcher {
        Matcher { q, kind: None, all_files: false, labels: Vec::new() }
    }

    pub fn of_kind(kind: entries::Kind) -> Matcher {
        Matcher { kind: Some(kind), ..Matcher::from_query(Query::default()) }
    }

    /// Every file (not folders): "Open whole subtree".
    pub fn all_files() -> Matcher {
        Matcher { all_files: true, ..Matcher::from_query(Query::default()) }
    }

    /// Only files in all of these sets (tags, people, favourites).
    pub fn with_labels(mut self, sets: Vec<LabelSet>) -> Matcher {
        self.labels = sets;
        self
    }

    pub fn query(&self) -> &Query {
        &self.q
    }

    /// The name alone (no folder, size or date): for quick checks.
    pub fn matches(&self, name: &str) -> bool {
        if self.all_files {
            return true;
        }
        if let Some(k) = self.kind {
            return entries::kind_of(&entries::ext_of(name), false) == k;
        }
        !self.q.is_empty() && self.q.matches_name(name, false)
    }

    /// One walked item in `dir`; `rel` is `dir` below where the search started.
    fn accepts(&self, dir: &Path, rel: &Path, it: &Item) -> bool {
        if self.all_files {
            return !it.is_dir;
        }
        if let Some(k) = self.kind {
            return !it.is_dir && entries::kind_of(&entries::ext_of(&it.name), false) == k;
        }
        if self.q.is_empty() {
            return false;
        }
        let modified = it.modified.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64);
        let facts = query::Facts { name: &it.name, rel_dir: rel, size: it.size, modified, is_dir: it.is_dir };
        if !self.q.matches(&facts) {
            return false;
        }
        if self.labels.is_empty() {
            return true;
        }
        let full = dir.join(&*it.name);
        self.labels.iter().all(|set| full.ancestors().any(|a| set.contains(a)))
    }
}
/// What a running search reports back to its tab.
pub struct Progress {
    pub scanned: Arc<AtomicU64>,
    pub done: Arc<AtomicBool>,
    /// How long the search took, in ms, once done.
    pub took_ms: Arc<AtomicU64>,
    pub capped: Arc<AtomicBool>,
}

/// Search for `query` in every drive (`scope` None, `roots` = the drives) or
/// below `scope`. Results arrive on `tx` in batches.
pub fn start(query: &str, scope: Option<PathBuf>, roots: &[PathBuf], tx: Sender<Vec<Entry>>, cancel: Arc<AtomicBool>, ctx: egui::Context) -> Progress {
    start_with(Matcher::new(query), scope, roots, tx, cancel, ctx)
}

/// Like `start`, with any matcher (a library: `Matcher::of_kind`).
pub fn start_with(m: Matcher, scope: Option<PathBuf>, roots: &[PathBuf], tx: Sender<Vec<Entry>>, cancel: Arc<AtomicBool>, ctx: egui::Context) -> Progress {
    let walk = match &scope {
        Some(d) => folder_walk(d),
        None => pc_walk(roots),
    };
    run(m, walk, scope, MAX_RESULTS, tx, cancel, ctx)
}

/// Chunks filtered per round: a finished walk of every drive holds millions of
/// items, and the cap has to bite before they're all turned into entries.
const CHUNKS_PER_ROUND: usize = 2048;

/// Match `walk` (running or done) against `m`, at most `cap` results.
fn run(m: Matcher, walk: Arc<Walk>, scope: Option<PathBuf>, cap: usize, tx: Sender<Vec<Entry>>, cancel: Arc<AtomicBool>, ctx: egui::Context) -> Progress {
    let done = Arc::new(AtomicBool::new(false));
    let took_ms = Arc::new(AtomicU64::new(0));
    let capped = Arc::new(AtomicBool::new(false));
    let progress = Progress { scanned: walk.scanned.clone(), done: done.clone(), took_ms: took_ms.clone(), capped: capped.clone() };
    std::thread::spawn(move || {
        let hold = Using::new(walk);
        let walk = &hold.0;
        let t0 = Instant::now();
        let mut seen = 0;
        let mut found = 0usize;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let walk_done = walk.done.load(Ordering::Acquire);
            let new: Vec<Arc<Chunk>> = {
                let chunks = walk.chunks.lock().unwrap();
                let end = chunks.len().min(seen + CHUNKS_PER_ROUND);
                chunks[seen..end].to_vec()
            };
            seen += new.len();
            let mut batch: Vec<Entry> = new
                .par_iter()
                .filter(|c| scope.as_ref().is_none_or(|s| c.dir.starts_with(s)))
                .flat_map_iter(|c| {
                    let rel = match &scope {
                        Some(s) => c.dir.strip_prefix(s).unwrap_or(&c.dir),
                        None => c.dir.as_path(),
                    };
                    let m = &m;
                    c.items.iter().filter(move |it| m.accepts(&c.dir, rel, it)).map(|it| to_entry(&c.dir, it))
                })
                .collect();
            let over = batch.len() > cap - found;
            batch.truncate(cap - found);
            if !batch.is_empty() {
                found += batch.len();
                if tx.send(batch).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
            if over || found >= cap {
                capped.store(true, Ordering::Relaxed);
                break;
            }
            let all_seen = seen == walk.chunks.lock().unwrap().len();
            if walk_done && all_seen {
                break;
            }
            if !all_seen {
                // More chunks already waiting: no nap.
                continue;
            }
            std::thread::sleep(Duration::from_millis(if found == 0 { 30 } else { 120 }));
        }
        took_ms.store(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
        done.store(true, Ordering::Release);
        ctx.request_repaint();
    });
    progress
}

fn to_entry(dir: &Path, it: &Item) -> Entry {
    let name = it.name.to_string();
    let ext = if it.is_dir { String::new() } else { entries::ext_of(&name) };
    Entry {
        path: dir.join(&*it.name),
        kind: entries::kind_of(&ext, it.is_dir),
        size: it.size,
        modified: it.modified,
        created: None,
        name,
        is_dir: it.is_dir,
        hidden: it.hidden,
        readonly: it.readonly,
        is_link: it.is_link,
        ext,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matcher_words_and_wildcards() {
        let m = Matcher::new("Holiday 2024");
        assert!(m.matches("holiday photos 2024.jpg"));
        assert!(m.matches("2024 HOLIDAY"));
        assert!(!m.matches("holiday 2023"));
        let m = Matcher::new("*.MKV");
        assert!(m.matches("Show S01E01.mkv"));
        assert!(!m.matches("mkv notes.txt"));
        assert!(!Matcher::new("  ").matches("anything"));
        assert!(Matcher::new("café").matches("Le Café.txt"));
        let v = Matcher::of_kind(entries::Kind::Video);
        assert!(v.matches("a.MKV") && !v.matches("a.txt"));
    }

    #[test]
    fn nested_roots_collapse() {
        let r = top_roots(vec!["/home".into(), "/".into(), "/mnt/d".into(), "/".into()]);
        assert_eq!(r, vec![PathBuf::from("/")]);
        let r = top_roots(vec!["C:\\".into(), "D:\\".into()]);
        assert_eq!(r.len(), 2);
    }

    fn collect(scope: Option<PathBuf>, roots: &[PathBuf], q: &str) -> (Vec<Entry>, bool) {
        let (tx, rx) = std::sync::mpsc::channel();
        let p = start(q, scope, roots, tx, Arc::new(AtomicBool::new(false)), egui::Context::default());
        let t = Instant::now();
        while !p.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
        (rx.try_iter().flatten().collect(), p.capped.load(Ordering::Relaxed))
    }

    #[test]
    fn finds_files_deep_and_reuses_the_walk() {
        let d = std::env::temp_dir().join(format!("trees-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("a/b/c")).unwrap();
        std::fs::write(d.join("a/b/c/Needle one.txt"), "x").unwrap();
        std::fs::write(d.join("a/needle-two.mkv"), "xy").unwrap();
        std::fs::write(d.join("a/b/hay.txt"), "x").unwrap();
        let (r, capped) = collect(None, &[d.clone()], "needle");
        assert!(!capped);
        let mut names: Vec<_> = r.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["Needle one.txt", "needle-two.mkv"]);
        assert_eq!(r.iter().find(|e| e.name == "needle-two.mkv").unwrap().size, 2);
        // A folder inside the cached drive walk is answered from it, scoped.
        let (r, _) = collect(Some(d.join("a/b")), &[], "needle");
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path, d.join("a/b/c/Needle one.txt"));
        let _ = std::fs::remove_dir_all(&d);
    }

    fn walk_of(dir: &Path) -> Arc<Walk> {
        let w = Walk::start(vec![dir.to_path_buf()]);
        let t = Instant::now();
        while !w.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        w
    }

    #[test]
    fn cap_holds_over_a_finished_walk() {
        let d = std::env::temp_dir().join(format!("trees-search-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for i in 0..30 {
            std::fs::create_dir_all(d.join(format!("d{i}"))).unwrap();
            for j in 0..10 {
                std::fs::write(d.join(format!("d{i}/clip{j}.mp4")), "x").unwrap();
            }
        }
        // Everything is in memory already (the cached all-drives case): the
        // first batch must still stop at the cap.
        let w = walk_of(&d);
        let (tx, rx) = std::sync::mpsc::channel();
        let p = run(Matcher::of_kind(entries::Kind::Video), w.clone(), None, 25, tx, Arc::new(AtomicBool::new(false)), egui::Context::default());
        let t = Instant::now();
        while !p.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let got: Vec<Entry> = rx.try_iter().flatten().collect();
        assert_eq!(got.len(), 25);
        assert!(p.capped.load(Ordering::Relaxed));
        // Under the cap: everything, not "capped".
        let (tx, rx) = std::sync::mpsc::channel();
        let p = run(Matcher::of_kind(entries::Kind::Video), w, None, 1000, tx, Arc::new(AtomicBool::new(false)), egui::Context::default());
        let t = Instant::now();
        while !p.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(rx.try_iter().flatten().count(), 300);
        assert!(!p.capped.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn superseded_walk_stops_only_when_unused() {
        let w = Walk::start(vec![]);
        assert!(!w.abandoned());
        let hold = Using::new(w.clone());
        w.supersede();
        assert!(!w.abandoned(), "a search still reads it");
        drop(hold);
        assert!(w.abandoned());
    }

    fn collect_with(m: Matcher, scope: Option<PathBuf>, roots: &[PathBuf]) -> Vec<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let p = start_with(m, scope, roots, tx, Arc::new(AtomicBool::new(false)), egui::Context::default());
        let t = Instant::now();
        while !p.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut v: Vec<String> = rx.try_iter().flatten().map(|e| e.name).collect();
        v.sort();
        v
    }

    #[test]
    fn filter_tokens_subtree_and_labels() {
        let d = std::env::temp_dir().join(format!("trees-search-tokens-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Shows/Season 2")).unwrap();
        std::fs::create_dir_all(d.join("Photos")).unwrap();
        std::fs::write(d.join("Shows/Season 2/ep1.mkv"), vec![0u8; 3000]).unwrap();
        std::fs::write(d.join("Shows/Season 2/ep1 sample.mkv"), vec![0u8; 10]).unwrap();
        std::fs::write(d.join("Shows/notes.txt"), "x").unwrap();
        std::fs::write(d.join("Photos/beach.jpg"), vec![0u8; 500]).unwrap();
        std::fs::write(d.join("ep2.mkv"), vec![0u8; 2000]).unwrap();
        let scope = Some(d.clone());
        assert_eq!(collect_with(Matcher::new("type:video -sample"), scope.clone(), &[]), ["ep1.mkv", "ep2.mkv"]);
        assert_eq!(collect_with(Matcher::new("size:>1kb"), scope.clone(), &[]), ["ep1.mkv", "ep2.mkv"]);
        assert_eq!(collect_with(Matcher::new("in:season ext:mkv"), scope.clone(), &[]), ["ep1 sample.mkv", "ep1.mkv"]);
        assert_eq!(collect_with(Matcher::new("\"ep1 sample\""), scope.clone(), &[]), ["ep1 sample.mkv"]);
        // Folders match names too, unless a file-only filter is used.
        assert_eq!(collect_with(Matcher::new("photos"), scope.clone(), &[]), ["Photos"]);
        assert!(collect_with(Matcher::new("photos size:>0"), scope.clone(), &[]).is_empty());
        // Every file below (the whole subtree), no folders.
        assert_eq!(collect_with(Matcher::all_files(), scope.clone(), &[]).len(), 5);
        // Tags: only files in the set, or below a tagged folder.
        let set: LabelSet = Arc::new([d.join("Photos")].into_iter().collect());
        assert_eq!(collect_with(Matcher::new("tag:trip").with_labels(vec![set]), scope.clone(), &[]), ["Photos", "beach.jpg"]);
        let none: LabelSet = Arc::new(Default::default());
        assert!(collect_with(Matcher::new("fav").with_labels(vec![none]), scope, &[]).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }
}
