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
//! keeps answering until the new one is complete). Sooner than that, a
//! search of a folder (up to `REVALIDATE_MAX_DIRS` folders below it) checks
//! each folder's modified time first and re-reads the ones that changed, and
//! every folder listing the app reads is copied into the cached walks, so a
//! file saved a moment ago is found (hunt A A18).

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
    /// Online only (see `Entry::cloud`).
    pub cloud: bool,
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
    /// Wall-clock time the walk started: a folder modified after this may
    /// have changed since it was read.
    started_wall: SystemTime,
    /// Folders checked since (see `revalidate`): (scope, as of when).
    validated: Mutex<Vec<(PathBuf, SystemTime)>>,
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
            started_wall: SystemTime::now(),
            validated: Mutex::new(Vec::new()),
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
    let Some(items) = read_items(&dir, |p| {
        let w = walk.clone();
        s.spawn(move |s| visit(s, w, p));
    }) else {
        return;
    };
    walk.scanned.fetch_add(items.len() as u64, Ordering::Relaxed);
    walk.chunks.lock().unwrap().push(Arc::new(Chunk { dir, items }));
}

/// One folder's items; `subdir` is called for each folder to walk into.
/// None if the folder can't be read.
fn read_items(dir: &Path, mut subdir: impl FnMut(PathBuf)) -> Option<Vec<Item>> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut items = Vec::new();
    for de in rd.flatten() {
        let Ok(ft) = de.file_type() else { continue };
        let name = de.file_name().to_string_lossy().into_owned();
        let is_link = ft.is_symlink();
        let is_dir = ft.is_dir();
        if is_dir && !is_link && !skip_dir(dir, &name) {
            subdir(de.path());
        }
        // On Windows this comes from the folder listing itself (no extra open).
        let meta = de.metadata().ok();
        let e = meta.as_ref().map(|m| Entry::from_meta(PathBuf::new(), name.clone(), m, is_link));
        items.push(Item {
            size: e.as_ref().map_or(0, |e| e.size),
            modified: e.as_ref().and_then(|e| e.modified),
            hidden: e.as_ref().is_some_and(|e| e.hidden),
            readonly: e.as_ref().is_some_and(|e| e.readonly),
            cloud: e.as_ref().is_some_and(|e| e.cloud),
            name: name.into_boxed_str(),
            is_dir,
            is_link,
        });
    }
    Some(items)
}

/// Walk folders the cached walk hasn't seen (made since), one thread.
fn visit_new(walk: &Walk, dir: PathBuf, known: &std::collections::HashSet<PathBuf>) {
    let mut todo = vec![dir];
    while let Some(d) = todo.pop() {
        let mut subs = Vec::new();
        let Some(items) = read_items(&d, |p| subs.push(p)) else { continue };
        todo.extend(subs.into_iter().filter(|p| !known.contains(p)));
        walk.scanned.fetch_add(items.len() as u64, Ordering::Relaxed);
        walk.chunks.lock().unwrap().push(Arc::new(Chunk { dir: d, items }));
    }
}

/// Put a fresh copy of one folder's contents into `walk` (replacing the
/// old one, if it has one).
fn replace_chunk(walk: &Walk, chunk: Chunk) {
    let mut chunks = walk.chunks.lock().unwrap();
    match chunks.iter().position(|c| c.dir.as_os_str() == chunk.dir.as_os_str()) {
        Some(i) => chunks[i] = Arc::new(chunk),
        None => chunks.push(Arc::new(chunk)),
    }
}

/// A folder search over a cached walk checks at most this many folders'
/// modified times first (one stat each, in parallel); bigger scopes wait
/// for the minute refresh and the listings the app reads.
const REVALIDATE_MAX_DIRS: usize = 20_000;
/// Checking again sooner than this is skipped (typing runs a search per pause).
const REVALIDATE_EVERY: Duration = Duration::from_secs(1);
/// File system times can lag or be coarse (FAT: 2 s): re-read a little early.
const MTIME_SLACK: Duration = Duration::from_secs(2);

/// Re-read the folders below `scope` that changed since `walk` (or the last
/// check) read them: a folder's modified time moves when an item in it is
/// added, removed or renamed. New subfolders are walked too.
fn revalidate(walk: &Walk, scope: &Path) {
    if !walk.done.load(Ordering::Acquire) {
        return;
    }
    let now = SystemTime::now();
    let checked = walk.validated.lock().unwrap().iter().filter(|(p, _)| scope.starts_with(p)).map(|(_, t)| *t).max();
    if checked.is_some_and(|t| now.duration_since(t).is_ok_and(|d| d < REVALIDATE_EVERY)) {
        return;
    }
    let since = checked.unwrap_or(walk.started_wall);
    // (index in `chunks`, folder): chunks are only ever replaced or added, so indexes hold.
    let mut dirs: Vec<(usize, PathBuf)> = {
        let chunks = walk.chunks.lock().unwrap();
        let mut v = Vec::new();
        for (i, c) in chunks.iter().enumerate().filter(|(_, c)| c.dir.starts_with(scope)) {
            if v.len() >= REVALIDATE_MAX_DIRS {
                return;
            }
            v.push((i, c.dir.clone()));
        }
        v
    };
    let cutoff = since.checked_sub(MTIME_SLACK).unwrap_or(since);
    // Outer folders first: one that's a link by now isn't followed, as the walk
    // doesn't, and nothing below it is asked for. Its files stop showing.
    dirs.sort_by_key(|(_, d)| d.components().count());
    let mut links = std::collections::HashSet::new();
    let mut changed: Vec<(&(usize, PathBuf), bool)> = Vec::new();
    for level in dirs.chunk_by(|a, b| a.1.components().count() == b.1.components().count()) {
        let found: Vec<_> = level
            .par_iter()
            .filter_map(|i| {
                let d = &i.1;
                if !links.is_empty() && d.ancestors().skip(1).any(|a| links.contains(a)) {
                    return Some((i, false));
                }
                // What's searched can be a link itself.
                let m = if walk.roots.contains(d) || d == scope { std::fs::metadata(d) } else { std::fs::symlink_metadata(d) };
                match m {
                    Ok(m) if !m.is_dir() => Some((i, false)),
                    Ok(m) => m.modified().map_or(true, |t| t >= cutoff).then_some((i, true)),
                    Err(e) => (e.kind() == std::io::ErrorKind::NotFound).then_some((i, true)),
                }
            })
            .collect();
        links.extend(found.iter().filter(|f| !f.1).map(|f| f.0 .1.clone()));
        changed.extend(found);
    }
    if !changed.is_empty() {
        let known: std::collections::HashSet<PathBuf> = dirs.iter().map(|(_, d)| d.clone()).collect();
        for ((i, d), folder) in changed {
            let mut subs = Vec::new();
            // Gone: an empty folder, so its files stop showing.
            let items = if folder { read_items(d, |p| subs.push(p)).unwrap_or_default() } else { Vec::new() };
            walk.chunks.lock().unwrap()[*i] = Arc::new(Chunk { dir: d.clone(), items });
            for s in subs.into_iter().filter(|p| !known.contains(p)) {
                visit_new(walk, s, &known);
            }
        }
    }
    let mut v = walk.validated.lock().unwrap();
    v.retain(|(p, _)| !p.starts_with(scope));
    v.push((scope.to_path_buf(), now));
}

/// Some cached walk holds `dir` (worth `refresh_dir` after reading it).
pub fn covered(dir: &Path) -> bool {
    let c = CACHE.lock().unwrap();
    let any = [&c.pc, &c.pc_next, &c.folder].into_iter().flatten().any(|w| w.covers(dir));
    any
}

/// The app just read `dir` (a folder listing): copy it into every cached
/// walk that covers it, so a search right after sees what's there now.
pub fn refresh_dir(dir: &Path, entries: &[Entry]) {
    let walks: Vec<Arc<Walk>> = {
        let c = CACHE.lock().unwrap();
        [&c.pc, &c.pc_next, &c.folder].into_iter().flatten().filter(|w| w.done.load(Ordering::Acquire) && w.covers(dir)).cloned().collect()
    };
    if walks.is_empty() {
        return;
    }
    let items = || -> Vec<Item> {
        entries
            .iter()
            .map(item_of)
            .collect()
    };
    for w in walks {
        let known: std::collections::HashSet<PathBuf> = w.chunks.lock().unwrap().iter().filter(|c| c.dir.starts_with(dir)).map(|c| c.dir.clone()).collect();
        replace_chunk(&w, Chunk { dir: dir.to_path_buf(), items: items() });
        for e in entries.iter().filter(|e| e.is_dir && !e.is_link && !known.contains(&e.path) && !skip_dir(dir, &e.name)) {
            visit_new(&w, e.path.clone(), &known);
        }
    }
}

fn item_of(e: &Entry) -> Item {
    Item { name: e.name.clone().into_boxed_str(), size: e.size, modified: e.modified, is_dir: e.is_dir, hidden: e.hidden, readonly: e.readonly, is_link: e.is_link, cloud: e.cloud }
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
///
/// The hold is taken while the cache is locked: a search starting right after
/// this one could otherwise replace the walk and stop it before this search
/// had claimed it, which looked like "0 matches".
fn pc_walk(roots: &[PathBuf]) -> Using {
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
            Using::new(w)
        }
        _ => {
            let w = Walk::start(roots);
            for old in [c.pc.replace(w.clone()), c.pc_next.take()].into_iter().flatten() {
                old.supersede();
            }
            Using::new(w)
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
/// (Held from the start, as in `pc_walk`.)
fn folder_walk(dir: &Path) -> Using {
    let mut c = CACHE.lock().unwrap();
    if let Some(w) = &c.pc {
        if w.covers(dir) && !w.stale() {
            return Using::new(w.clone());
        }
    }
    if let Some(w) = &c.folder {
        if w.covers(dir) && (!w.done.load(Ordering::Acquire) || !w.stale()) {
            return Using::new(w.clone());
        }
    }
    let w = Walk::start(vec![dir.to_path_buf()]);
    if let Some(old) = c.folder.replace(w.clone()) {
        old.supersede();
    }
    Using::new(w)
}

/// The walk for a shelf's folders: the drives' list if it has them all, else
/// one of their own. Never in the place of the drives' list.
fn shelf_walk(roots: &[PathBuf]) -> Using {
    if roots.is_empty() {
        return Using::new(Walk::start(Vec::new())); // only files put there: nothing to walk
    }
    let mut c = CACHE.lock().unwrap();
    if let Some(w) = c.pc.as_ref().filter(|w| !w.stale() && roots.iter().all(|r| w.covers(r))) {
        return Using::new(w.clone());
    }
    if let Some(w) = c.folder.as_ref().filter(|w| w.roots == roots && (!w.done.load(Ordering::Acquire) || !w.stale())) {
        return Using::new(w.clone());
    }
    let w = Walk::start(roots.to_vec());
    if let Some(old) = c.folder.replace(w.clone()) {
        old.supersede();
    }
    Using::new(w)
}

/// Files carrying a tag, a person or a star, looked up before the first item
/// is tested. A folder in the set covers everything below it (folders
/// are tagged by path).
pub type LabelSet = Arc<std::collections::HashSet<PathBuf>>;

/// Finds a search's label sets (wanted, left out). Runs on the search's own
/// thread, as it reads the label store and checks each file is still there;
/// the flag says the search was cancelled.
pub type LabelLookup = Box<dyn FnOnce(&AtomicBool) -> (Vec<LabelSet>, Vec<LabelSet>) + Send + Sync>;

/// A search typed by the user, ready to test items against (see
/// `query.rs` for the filter tokens). Or a library: every file of one kind
/// (all videos...). Or every file below a folder (the whole subtree).
pub struct Matcher {
    q: Query,
    kind: Option<entries::Kind>,
    all_files: bool,
    /// Every set must hold the file (or a folder above it).
    labels: Vec<LabelSet>,
    /// No set may hold the file or a folder above it (`-tag:`, `-fav`...).
    not_labels: Vec<LabelSet>,
    /// Fills in `labels` and `not_labels` once the search's thread runs.
    lookup: Option<LabelLookup>,
}

impl Matcher {
    pub fn new(query: &str) -> Matcher {
        Matcher::from_query(Query::parse(query, crate::folderinfo::now_secs()))
    }

    pub fn from_query(q: Query) -> Matcher {
        Matcher { q, kind: None, all_files: false, labels: Vec::new(), not_labels: Vec::new(), lookup: None }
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

    /// Leave out files in any of these sets (`-tag:`, `-person:`, `-fav`).
    pub fn without_labels(mut self, sets: Vec<LabelSet>) -> Matcher {
        self.not_labels = sets;
        self
    }

    /// Look the label sets up when the search runs, not now.
    pub fn with_lookup(mut self, f: LabelLookup) -> Matcher {
        self.lookup = Some(f);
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
            return !it.is_dir && item_kind(dir, it) == k;
        }
        if self.q.is_empty() {
            return false;
        }
        let modified = it.modified.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64);
        // The real kind only when a type: filter asks (it may read a .ts file's first bytes).
        let kind = self.q.uses_kinds().then(|| item_kind(dir, it));
        let facts = query::Facts { name: &it.name, rel_dir: rel, size: it.size, modified, is_dir: it.is_dir, kind };
        if !self.q.matches(&facts) {
            return false;
        }
        if self.labels.is_empty() && self.not_labels.is_empty() {
            return true;
        }
        let full = dir.join(&*it.name);
        let held = |set: &LabelSet| full.ancestors().any(|a| set.contains(a));
        self.labels.iter().all(held) && !self.not_labels.iter().any(held)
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

/// Search below each of a shelf's folders, and among the files put on it by hand.
/// The files are looked at last: the drive one is on may take a while.
pub fn start_shelf(m: Matcher, shelf: crate::shelf::Shelf, tx: Sender<Vec<Entry>>, cancel: Arc<AtomicBool>, ctx: egui::Context) -> Progress {
    let roots = shelf.search_roots();
    let walk = shelf_walk(&roots);
    let within = roots.clone();
    let extra = move || {
        let files = crate::shelf::single_files(&shelf);
        // Below one of the folders, the walk found it.
        files.iter().filter(|e| !roots.iter().any(|r| e.path.starts_with(r))).filter_map(|e| Some(Chunk { dir: e.path.parent()?.to_path_buf(), items: vec![item_of(e)] })).collect()
    };
    run_in(m, walk, None, Some(within), Some(Box::new(extra)), MAX_RESULTS, tx, cancel, ctx)
}

/// Items from elsewhere, read on the search's thread.
type Extra = Box<dyn FnOnce() -> Vec<Chunk> + Send>;

/// Chunks filtered per round: a finished walk of every drive holds millions of
/// items, and the cap has to bite before they're all turned into entries.
const CHUNKS_PER_ROUND: usize = 2048;

/// Match `walk` (running or done) against `m`, at most `cap` results.
fn run(m: Matcher, hold: Using, scope: Option<PathBuf>, cap: usize, tx: Sender<Vec<Entry>>, cancel: Arc<AtomicBool>, ctx: egui::Context) -> Progress {
    run_in(m, hold, scope, None, None, cap, tx, cancel, ctx)
}

/// `run`, only below `within` if that's given, plus the `extra` items.
#[allow(clippy::too_many_arguments)]
fn run_in(mut m: Matcher, hold: Using, scope: Option<PathBuf>, within: Option<Vec<PathBuf>>, extra: Option<Extra>, cap: usize, tx: Sender<Vec<Entry>>, cancel: Arc<AtomicBool>, ctx: egui::Context) -> Progress {
    let done = Arc::new(AtomicBool::new(false));
    let took_ms = Arc::new(AtomicU64::new(0));
    let capped = Arc::new(AtomicBool::new(false));
    let progress = Progress { scanned: hold.0.scanned.clone(), done: done.clone(), took_ms: took_ms.clone(), capped: capped.clone() };
    std::thread::spawn(move || {
        let hold = hold;
        let walk = &hold.0;
        let t0 = Instant::now();
        if let Some(find) = m.lookup.take() {
            (m.labels, m.not_labels) = find(&cancel);
        }
        let m = m;
        if let Some(s) = &scope {
            revalidate(walk, s);
        }
        for r in within.iter().flatten() {
            revalidate(walk, r);
        }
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
                .filter(|c| scope.as_ref().is_none_or(|s| c.dir.starts_with(s)) && within.as_ref().is_none_or(|w| w.iter().any(|r| c.dir.starts_with(r))))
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
        if let Some(extra) = extra.filter(|_| found < cap && !cancel.load(Ordering::Relaxed)) {
            let more: Vec<Entry> = extra().iter().flat_map(|c| c.items.iter().filter(|it| m.accepts(&c.dir, &c.dir, it)).map(|it| to_entry(&c.dir, it))).take(cap - found).collect();
            if found + more.len() >= cap {
                capped.store(true, Ordering::Relaxed);
            }
            if !more.is_empty() && tx.send(more).is_err() {
                return;
            }
        }
        took_ms.store(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
        done.store(true, Ordering::Release);
        ctx.request_repaint();
    });
    progress
}

/// A walked item's kind: a `.ts` is checked for being a real video
/// (BUGS-wed #7). Search threads only, never the UI thread.
fn item_kind(dir: &Path, it: &Item) -> entries::Kind {
    let ext = if it.is_dir { String::new() } else { entries::ext_of(&it.name) };
    let k = entries::kind_of(&ext, it.is_dir);
    if crate::tsniff::ambiguous(&ext) {
        return crate::tsniff::kind(&dir.join(&*it.name), &it.name);
    }
    k
}

fn to_entry(dir: &Path, it: &Item) -> Entry {
    let name = it.name.to_string();
    let ext = if it.is_dir { String::new() } else { entries::ext_of(&name) };
    let path = dir.join(&*it.name);
    Entry {
        kind: entries::kind_at(&path, &name, &ext, it.is_dir),
        path,
        size: it.size,
        modified: it.modified,
        created: None,
        name,
        is_dir: it.is_dir,
        hidden: it.hidden,
        readonly: it.readonly,
        is_link: it.is_link,
        cloud: it.cloud,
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

    /// Checking again what changed follows no link that took a folder's place.
    #[cfg(windows)]
    #[test]
    fn a_folder_that_became_a_link_isnt_searched() {
        let d = std::env::temp_dir().join(format!("trees-search-relink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("top/a/b")).unwrap();
        std::fs::write(d.join("top/a/needle1.txt"), "x").unwrap();
        std::fs::write(d.join("top/a/b/needle2.txt"), "x").unwrap();
        std::fs::write(d.join("top/needle3.txt"), "x").unwrap();
        let walk = Walk::start(vec![d.join("top")]);
        let t = Instant::now();
        while !walk.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let find = || {
            let mut v: Vec<String> = walk.chunks.lock().unwrap().iter().flat_map(|c| c.items.iter().filter(|i| !i.is_dir && !i.is_link).map(|i| i.name.to_string()).collect::<Vec<_>>()).collect();
            v.sort();
            v
        };
        assert_eq!(find(), ["needle1.txt", "needle2.txt", "needle3.txt"]);
        std::fs::rename(d.join("top/a"), d.join("old")).unwrap();
        if std::os::windows::fs::symlink_dir(d.join("old"), d.join("top/a")).is_err() {
            assert!(std::env::var_os("CI").is_none());
            return;
        }
        std::fs::write(d.join("old/needle4.txt"), "x").unwrap();
        std::fs::write(d.join("old/b/needle5.txt"), "x").unwrap();
        revalidate(&walk, &d.join("top"));
        assert_eq!(find(), ["needle3.txt"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_shelf_search_covers_its_folders_and_hand_put_files_only() {
        let d = std::env::temp_dir().join(format!("trees-search-shelf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for s in ["a/deep", "b", "c"] {
            std::fs::create_dir_all(d.join(s)).unwrap();
        }
        for f in ["a/deep/needle1.txt", "b/needle2.txt", "c/needle3.txt", "c/needle4.txt", "c/hay.txt"] {
            std::fs::write(d.join(f), "x").unwrap();
        }
        let files = ["c/needle3.txt", "c/hay.txt", "b/needle2.txt"].iter().map(|f| d.join(f)).collect();
        let shelf = crate::shelf::Shelf { folders: vec![d.join("a"), d.join("b")], files, ..Default::default() };
        let (tx, rx) = std::sync::mpsc::channel();
        let p = start_shelf(Matcher::new("needle"), shelf, tx, Arc::new(AtomicBool::new(false)), egui::Context::default());
        let t = Instant::now();
        while !p.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut names: Vec<String> = rx.try_iter().flatten().map(|e| e.name).collect();
        names.sort();
        assert_eq!(names, ["needle1.txt", "needle2.txt", "needle3.txt"]);
        // No folders, and every drive's list at hand: still only the shelf's own files.
        let (tx, rx) = std::sync::mpsc::channel();
        let walk = Using::new(walk_of(&d));
        let one = Entry::from_path(&d.join("c/needle3.txt")).unwrap();
        let extra: Extra = Box::new(move || vec![Chunk { dir: one.path.parent().unwrap().to_path_buf(), items: vec![item_of(&one)] }]);
        let p = run_in(Matcher::new("needle"), walk, None, Some(Vec::new()), Some(extra), 100, tx, Arc::new(AtomicBool::new(false)), egui::Context::default());
        while !p.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(40) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(rx.try_iter().flatten().map(|e| e.name).collect::<Vec<_>>(), ["needle3.txt"]);
        assert!(shelf_walk(&[]).0.roots.is_empty());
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
        let p = run(Matcher::of_kind(entries::Kind::Video), Using::new(w.clone()), None, 25, tx, Arc::new(AtomicBool::new(false)), egui::Context::default());
        let t = Instant::now();
        while !p.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let got: Vec<Entry> = rx.try_iter().flatten().collect();
        assert_eq!(got.len(), 25);
        assert!(p.capped.load(Ordering::Relaxed));
        // Under the cap: everything, not "capped".
        let (tx, rx) = std::sync::mpsc::channel();
        let p = run(Matcher::of_kind(entries::Kind::Video), Using::new(w), None, 1000, tx, Arc::new(AtomicBool::new(false)), egui::Context::default());
        let t = Instant::now();
        while !p.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(rx.try_iter().flatten().count(), 300);
        assert!(!p.capped.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn typescript_is_not_video() {
        // BUGS-wed #7: All videos listed index.d.ts from node_modules.
        let d = std::env::temp_dir().join(format!("trees-search-ts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("web/node_modules/escape")).unwrap();
        std::fs::create_dir_all(d.join("rec")).unwrap();
        std::fs::write(d.join("web/node_modules/escape/index.d.ts"), "declare const x: 1;").unwrap();
        std::fs::write(d.join("web/app.ts"), "export {}").unwrap();
        let mut ts = vec![0u8; 188 * 4];
        for i in 0..4 {
            ts[i * 188] = 0x47;
        }
        std::fs::write(d.join("rec/news.ts"), &ts).unwrap();
        std::fs::write(d.join("rec/movie.mkv"), "x").unwrap();
        let scope = Some(d.clone());
        let in_project = crate::tsniff::code_tree(&d);
        let vids = collect_with(Matcher::of_kind(entries::Kind::Video), scope.clone(), &[]);
        assert!(!vids.iter().any(|n| n == "index.d.ts" || n == "app.ts"), "{vids:?}");
        assert!(vids.iter().any(|n| n == "movie.mkv"));
        if !in_project {
            assert_eq!(vids, ["movie.mkv", "news.ts"]);
            assert_eq!(collect_with(Matcher::new("type:video ext:ts"), scope.clone(), &[]), ["news.ts"]);
        }
        let code = collect_with(Matcher::new("type:code ext:ts"), scope.clone(), &[]);
        assert!(code.contains(&"index.d.ts".to_string()) && code.contains(&"app.ts".to_string()), "{code:?}");
        // Results carry the right kind (the Type column reads it).
        let (tx, rx) = std::sync::mpsc::channel();
        let p = start("app", scope, &[], tx, Arc::new(AtomicBool::new(false)), egui::Context::default());
        let t = Instant::now();
        while !p.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let got: Vec<Entry> = rx.try_iter().flatten().collect();
        let app = got.iter().find(|e| e.name == "app.ts").unwrap();
        assert_eq!(app.kind, entries::Kind::Code);
        assert_eq!(entries::type_label(app), "TS source");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn names_in(w: Arc<Walk>, scope: &Path, m: Matcher) -> Vec<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let p = run(m, Using::new(w), Some(scope.to_path_buf()), 1000, tx, Arc::new(AtomicBool::new(false)), egui::Context::default());
        let t = Instant::now();
        while !p.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut v: Vec<String> = rx.try_iter().flatten().map(|e| e.name).collect();
        v.sort();
        v
    }

    #[test]
    fn new_files_show_up_before_the_refresh() {
        // Hunt A A18: a file saved a moment ago wasn't found for a minute.
        let d = std::env::temp_dir().join(format!("trees-search-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("a")).unwrap();
        std::fs::write(d.join("a/old-hunt.txt"), "x").unwrap();
        std::fs::write(d.join("a/gone-hunt.txt"), "x").unwrap();
        let w = walk_of(&d);
        assert_eq!(names_in(w.clone(), &d, Matcher::new("hunt")), ["gone-hunt.txt", "old-hunt.txt"]);
        std::fs::write(d.join("a/fresh-hunt.txt"), "x").unwrap();
        std::fs::remove_file(d.join("a/gone-hunt.txt")).unwrap();
        std::fs::create_dir_all(d.join("a/new/deeper")).unwrap();
        std::fs::write(d.join("a/new/deeper/deep-hunt.txt"), "x").unwrap();
        // The search checks folder times first (the last check was long enough ago).
        w.validated.lock().unwrap().clear();
        assert_eq!(names_in(w.clone(), &d, Matcher::new("hunt")), ["deep-hunt.txt", "fresh-hunt.txt", "old-hunt.txt"]);
        // A folder listing the app read goes straight in, too.
        std::fs::write(d.join("listed-hunt.txt"), "x").unwrap();
        let listing = entries::list_dir(&d).unwrap();
        // Tests running beside this one start searches too, and those put
        // their own walk in the one cache: try again if that happened.
        let landed = (0..200).any(|_| {
            CACHE.lock().unwrap().folder = Some(w.clone());
            let seen = covered(&d);
            refresh_dir(&d, &listing);
            let chunks = w.chunks.lock().unwrap();
            let top = chunks.iter().find(|c| c.dir == d).unwrap();
            seen && top.items.iter().any(|it| &*it.name == "listed-hunt.txt")
        });
        assert!(landed);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn searches_started_together_all_get_their_answer() {
        // A second search could stop the first one's walk before the first
        // had claimed it: "0 matches".
        let d = std::env::temp_dir().join(format!("trees-search-together-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for i in 0..40 {
            std::fs::create_dir_all(d.join(format!("s{i}/sub"))).unwrap();
            std::fs::write(d.join(format!("s{i}/sub/find-me.txt")), "x").unwrap();
        }
        for _ in 0..5 {
            let runs: Vec<_> = (0..40)
                .map(|i| {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let p = start_with(Matcher::new("find-me"), Some(d.join(format!("s{i}"))), &[], tx, Arc::new(AtomicBool::new(false)), egui::Context::default());
                    (p, rx)
                })
                .collect();
            for (i, (p, rx)) in runs.iter().enumerate() {
                let t = Instant::now();
                while !p.done.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(60) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(rx.try_iter().flatten().count(), 1, "s{i}");
            }
        }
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
        assert!(collect_with(Matcher::new("fav").with_labels(vec![none]), scope.clone(), &[]).is_empty());
        // Left out: the tagged folder and everything in it.
        let set: LabelSet = Arc::new([d.join("Photos")].into_iter().collect());
        assert_eq!(collect_with(Matcher::new("type:image,video -tag:trip").without_labels(vec![set]), scope.clone(), &[]), ["ep1 sample.mkv", "ep1.mkv", "ep2.mkv"]);
        let star: LabelSet = Arc::new([d.join("ep2.mkv")].into_iter().collect());
        assert_eq!(collect_with(Matcher::new("ext:mkv -fav").without_labels(vec![star.clone()]), scope.clone(), &[]), ["ep1 sample.mkv", "ep1.mkv"]);
        // Sets found by the search itself, off the thread that started it.
        let me = std::thread::current().id();
        let lookup: LabelLookup = Box::new(move |_| {
            assert_ne!(std::thread::current().id(), me, "the label lookup ran on the caller's thread");
            (Vec::new(), vec![star])
        });
        assert_eq!(collect_with(Matcher::new("ext:mkv -fav").with_lookup(lookup), scope, &[]), ["ep1 sample.mkv", "ep1.mkv"]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
