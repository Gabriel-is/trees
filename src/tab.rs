//! One browser tab: where it is, its history, what's listed, what's selected.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

use eframe::egui;

use crate::entries::{self, Entry, Sort};
use crate::shelf::Shelf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    Folder(PathBuf),
    /// "This PC": drives and the standard folders.
    Computer,
    /// Several folders and labelled files in one view.
    Shelf(Shelf),
}

impl Location {
    pub fn folder(&self) -> Option<&Path> {
        match self {
            Location::Folder(p) => Some(p),
            Location::Computer | Location::Shelf(_) => None,
        }
    }

    pub fn shelf(&self) -> Option<&Shelf> {
        match self {
            Location::Shelf(s) => Some(s),
            _ => None,
        }
    }

    /// What's directly in `dir` shows here.
    pub fn shows(&self, dir: &Path) -> bool {
        match self {
            Location::Folder(p) => p == dir,
            Location::Shelf(s) => s.holds(dir),
            Location::Computer => false,
        }
    }

    /// As a path in the saved tabs and groups: a shelf by its number. An
    /// older trees finds no such folder and leaves it out.
    pub fn saved(&self) -> Option<PathBuf> {
        match self {
            Location::Folder(p) => Some(p.clone()),
            Location::Shelf(s) => Some(PathBuf::from(format!("shelf:{}", s.id))),
            Location::Computer => None,
        }
    }

    /// The shelf a saved path stands for.
    pub fn saved_shelf(p: &Path, shelves: &[Shelf]) -> Option<Location> {
        let id: u64 = p.to_str()?.strip_prefix("shelf:")?.parse().ok()?;
        shelves.iter().find(|s| s.id == id).cloned().map(Location::Shelf)
    }

    /// Where pasted, dropped and new files go.
    pub fn target(&self) -> Option<&Path> {
        match self {
            Location::Folder(p) => Some(p),
            Location::Shelf(s) => s.target(),
            Location::Computer => None,
        }
    }

    pub fn title(&self) -> String {
        match self {
            Location::Computer => "This PC".into(),
            Location::Shelf(s) => s.name.clone(),
            Location::Folder(p) => p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string()),
        }
    }
}

/// Returns once the watcher has let go of the folders.
fn release(w: &mut notify::RecommendedWatcher, dirs: &[PathBuf]) {
    use notify::Watcher;
    for d in dirs {
        let _ = w.unwatch(d);
    }
    let _ = w.configure(notify::Config::default()); // answered after the ones before it
}

/// What tells a tab that its folders changed: a watcher for each drive.
struct Watching {
    dirs: Vec<PathBuf>,
    on: std::sync::Mutex<Watchers>,
    /// Those of the reading before, each until its drive's new one is ready.
    before: std::sync::Mutex<Watchers>,
    /// Drives still being set up.
    setting_up: std::sync::Mutex<Vec<String>>,
    /// Not wanted any more.
    stop: AtomicBool,
}

type Watchers = Vec<(String, notify::RecommendedWatcher)>;

impl Watching {
    fn stop(&self) -> Watchers {
        self.stop.store(true, Ordering::SeqCst);
        // A thread that's setting one up puts it in `on` under this lock, or sees the stop.
        let mut v = std::mem::take(&mut *self.on.lock().unwrap());
        v.append(&mut self.before.lock().unwrap());
        v
    }

    #[cfg(test)]
    fn ready(&self) -> bool {
        self.setting_up.lock().unwrap().is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabView {
    Files,
    Space,
    /// The tree map of a folder (app/treemap.rs).
    TreeMap,
}

/// The selected paths. Every change takes a new generation number, so
/// per-frame readers (status bar, preview pane) can cache what they derive
/// instead of re-scanning a 100k-result list each frame.
#[derive(Default)]
pub struct Selection {
    set: HashSet<PathBuf>,
    gen: u64,
}

fn next_gen() -> u64 {
    static GEN: AtomicU64 = AtomicU64::new(1);
    GEN.fetch_add(1, Ordering::Relaxed)
}

impl std::ops::Deref for Selection {
    type Target = HashSet<PathBuf>;
    fn deref(&self) -> &HashSet<PathBuf> {
        &self.set
    }
}

impl Selection {
    pub fn gen(&self) -> u64 {
        self.gen
    }

    pub fn clear(&mut self) {
        if !self.set.is_empty() {
            self.set.clear();
            self.gen = next_gen();
        }
    }

    pub fn insert(&mut self, p: PathBuf) -> bool {
        let new = self.set.insert(p);
        if new {
            self.gen = next_gen();
        }
        new
    }

    pub fn remove(&mut self, p: &Path) -> bool {
        let had = self.set.remove(p);
        if had {
            self.gen = next_gen();
        }
        had
    }

    pub fn retain(&mut self, f: impl FnMut(&PathBuf) -> bool) {
        let n = self.set.len();
        self.set.retain(f);
        if self.set.len() != n {
            self.gen = next_gen();
        }
    }
}

impl FromIterator<PathBuf> for Selection {
    fn from_iter<I: IntoIterator<Item = PathBuf>>(it: I) -> Self {
        Selection { set: it.into_iter().collect(), gen: next_gen() }
    }
}

impl<const N: usize> From<[PathBuf; N]> for Selection {
    fn from(a: [PathBuf; N]) -> Self {
        a.into_iter().collect()
    }
}

/// Count, files and bytes of what's selected (for the status bar and pane).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SelStats {
    pub count: usize,
    pub files: usize,
    pub bytes: u64,
}

/// `selected_entries` as indices, valid while its key matches.
struct SelCache {
    key: (u64, u64, usize, usize, u64),
    idx: Vec<usize>,
    stats: SelStats,
}

/// A cheap fingerprint of `visible` (an integer pass, no path hashing).
fn hash_indices(v: &[usize]) -> u64 {
    v.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &i| (h ^ i as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

/// Per-folder counts of a library's results, grown batch by batch (see
/// `Tab::library_folders`).
#[derive(Default)]
pub struct FacetCounts {
    /// folder → (files, bytes, depth in components)
    m: std::collections::HashMap<PathBuf, (usize, u64, u16)>,
    /// Files counted so far.
    pub fed: usize,
}

impl FacetCounts {
    pub fn add(&mut self, p: &Path, size: u64) {
        self.fed += 1;
        for a in p.ancestors().skip(1).take(8) {
            if a.parent().is_none() || a.as_os_str().is_empty() {
                break; // a drive root says nothing
            }
            if let Some(x) = self.m.get_mut(a) {
                x.0 += 1;
                x.1 += size;
            } else {
                let depth = a.components().count() as u16;
                self.m.insert(a.to_path_buf(), (1, size, depth));
            }
        }
    }

    /// The `n` folders worth showing as chips.
    pub fn pick(&self, n: usize) -> Vec<(PathBuf, usize, u64)> {
        let mut all: Vec<(&Path, usize, u64, u16)> = self.m.iter().map(|(p, &(c, b, d))| (p.as_path(), c, b, d)).collect();
        // Most files first; for equal counts the deeper folder (the one that says more).
        all.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(b.3.cmp(&a.3)).then_with(|| a.0.cmp(b.0)));
        let mut out: Vec<(PathBuf, usize, u64)> = Vec::new();
        for (p, c, b, _) in all {
            if c < 2 && !out.is_empty() {
                break;
            }
            // Same files as one already picked (a chain like Users > g > Videos): skip.
            if out.iter().any(|(q, qc, _)| *qc == c && (q.starts_with(p) || p.starts_with(q))) {
                continue;
            }
            out.push((p.to_path_buf(), c, b));
            if out.len() >= n {
                break;
            }
        }
        out
    }
}

/// A search through subfolders, running on its own thread.
pub struct Search {
    pub query: String,
    pub rx: Receiver<Vec<Entry>>,
    pub cancel: Arc<AtomicBool>,
    pub done: Arc<AtomicBool>,
    pub scanned: Arc<std::sync::atomic::AtomicU64>,
    pub took_ms: Arc<std::sync::atomic::AtomicU64>,
    pub capped: Arc<AtomicBool>,
    /// A library (every video on the PC...) rather than a typed search.
    pub library: Option<entries::Kind>,
    /// A plain list the box filters like a folder (a library, or every
    /// file below a folder) rather than results of what was typed.
    pub listing: bool,
    /// The folder a typed search started from: results come grouped,
    /// this folder first, then deeper folders, then everywhere else.
    pub origin: Option<PathBuf>,
    /// Searched every drive (the scope button, or This PC) rather than
    /// below the tab's folder. Kept per search, so the breadcrumb and the
    /// status bar don't read the box's current scope.
    pub everywhere: bool,
}

impl Drop for Search {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub struct Rename {
    pub path: PathBuf,
    pub text: String,
    /// Select the name without its extension on the first frame.
    pub fresh: bool,
}

pub struct Tab {
    pub loc: Location,
    pub back: Vec<Location>,
    pub forward: Vec<Location>,
    pub view: TabView,
    /// Everything in the folder (or search results), sorted.
    pub entries: Vec<Entry>,
    /// Indices into `entries` that are shown (hidden files and filter applied).
    pub visible: Vec<usize>,
    pub error: Option<String>,
    /// A shelf's folders that couldn't be read, and why.
    pub notes: Vec<String>,
    /// Files put on the shelf by hand (a search looks at them too).
    pub missing: Vec<PathBuf>,
    /// Not watched for now (see `let_go`).
    pub unwatched: bool,
    /// Shelves: only the one on screen is watched, and not during a move.
    pub may_watch: bool,
    pub loading: Option<Receiver<std::io::Result<Listing>>>,
    /// The sort the last `poll` asked for: a reload sorts on its worker with it.
    pub sort_hint: Sort,
    /// The last folder listing, compactly, for the watcher's "what changed"
    /// and for keeping the selection without hashing every path.
    fingerprint: Option<Arc<Fingerprint>>,
    /// Search results are in grouped order for this sort (so a new batch
    /// can be merged in rather than everything re-sorted).
    merged: Option<Sort>,
    pub selected: Selection,
    sel_cache: RefCell<Option<SelCache>>,
    /// Bumped whenever `entries` may have changed (every `refilter`, every
    /// re-sort), so `sel_cache` never maps old indices onto a new listing.
    view_gen: u64,
    /// Index into `visible` where a Shift-selection starts.
    pub anchor: Option<usize>,
    /// Keyboard focus (index into `visible`).
    pub focus: Option<usize>,
    pub filter: String,
    pub search: Option<Search>,
    pub rename: Option<Rename>,
    pub scroll_to: Option<usize>,
    /// Paths to select once the next listing arrives (after paste, new folder).
    pub select_after_load: Vec<PathBuf>,
    pub rename_after_load: Option<PathBuf>,
    watcher: Option<Arc<Watching>>,
    /// One of the shelf's folders answered too late: the next read waits for it.
    slow: Arc<crate::shelf::Slow>,
    dirty: Arc<AtomicBool>,
    pub dirty_since: Option<f64>,
    /// Rubber-band selection start (screen position).
    pub band: Option<egui::Pos2>,
    pub type_ahead: (String, f64),
    /// Back-stack depth at which Back returns to the space screens (set when
    /// a space screen sent you to a file).
    pub space_return: Option<usize>,
    /// In a library: only files below this folder.
    pub lib_folder: Option<PathBuf>,
    /// A library's per-folder counts, fed as batches arrive.
    facets: FacetCounts,
    /// The chips last picked from `facets`: (files counted then, when, chips).
    lib_cache: Option<(usize, std::time::Instant, Vec<(PathBuf, usize, u64)>)>,
    /// What the folder watcher saw change here, newest last: (when, added,
    /// removed, modified). Cleared when the tab moves.
    pub changes: Vec<Change>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Change {
    pub at: f64,
    pub added: usize,
    pub removed: usize,
    pub modified: usize,
}

/// What changed between two listings of the same folder.
pub fn diff_listing(old: &[Entry], new: &[Entry]) -> (usize, usize, usize) {
    use std::collections::HashMap;
    let before: HashMap<&Path, Option<std::time::SystemTime>> = old.iter().map(|e| (e.path.as_path(), e.modified)).collect();
    let after: HashSet<&Path> = new.iter().map(|e| e.path.as_path()).collect();
    let added = new.iter().filter(|e| !before.contains_key(e.path.as_path())).count();
    let removed = old.iter().filter(|e| !after.contains(e.path.as_path())).count();
    let modified = new.iter().filter(|e| before.get(e.path.as_path()).is_some_and(|m| *m != e.modified)).count();
    (added, removed, modified)
}

/// A folder read on a worker: already sorted, fingerprinted, and diffed
/// against the listing before it, so the UI thread only swaps it in.
pub struct Listing {
    pub entries: Vec<Entry>,
    pub sort: Sort,
    pub fingerprint: Arc<Fingerprint>,
    /// (added, removed, modified) against the previous listing of this folder.
    pub diff: Option<(usize, usize, usize)>,
    /// A shelf's folders that couldn't be read, and why.
    pub notes: Vec<String>,
    /// The ones of `entries` put on the shelf by hand.
    pub missing: Vec<PathBuf>,
}

/// What a folder held: (hash of path, modified) per entry, sorted by hash.
/// About 24 bytes an entry, against ~300 for the entries themselves.
pub struct Fingerprint {
    pub dir: PathBuf,
    items: Vec<(u64, Option<std::time::SystemTime>)>,
}

/// Hashed the way paths compare (`C:/x/a` and `C:\x\a` are the same file), so
/// a path typed with forward slashes still finds its entry.
pub fn path_hash(p: &Path) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    p.hash(&mut h);
    h.finish()
}

impl Fingerprint {
    pub fn of(dir: &Path, entries: &[Entry]) -> Fingerprint {
        let mut items: Vec<_> = entries.iter().map(|e| (path_hash(&e.path), e.modified)).collect();
        items.sort_unstable_by_key(|i| i.0);
        Fingerprint { dir: dir.to_path_buf(), items }
    }

    pub fn contains(&self, p: &Path) -> bool {
        self.items.binary_search_by_key(&path_hash(p), |i| i.0).is_ok()
    }

    /// (added, removed, modified) going from `self` to `new`: one merge walk.
    pub fn diff(&self, new: &Fingerprint) -> (usize, usize, usize) {
        let (a, b) = (&self.items, &new.items);
        let (mut i, mut j) = (0, 0);
        let (mut added, mut removed, mut modified) = (0, 0, 0);
        while i < a.len() || j < b.len() {
            match (a.get(i), b.get(j)) {
                (Some(x), Some(y)) if x.0 == y.0 => {
                    modified += usize::from(x.1 != y.1);
                    i += 1;
                    j += 1;
                }
                (Some(x), Some(y)) if x.0 < y.0 => {
                    removed += 1;
                    i += 1;
                }
                (Some(_), None) => {
                    removed += 1;
                    i += 1;
                }
                _ => {
                    added += 1;
                    j += 1;
                }
            }
        }
        (added, removed, modified)
    }
}

/// Read, sort and diff a folder (the worker's half of `Tab::reload`).
pub fn read_listing(dir: &Path, sort: Sort, prev: Option<&Fingerprint>) -> std::io::Result<Listing> {
    let mut entries = entries::list_dir(dir).map_err(|e| crate::dircache::or_no_drive(dir, e))?;
    entries::sort_entries(&mut entries, sort);
    let fingerprint = Arc::new(Fingerprint::of(dir, &entries));
    let diff = prev.filter(|p| p.dir == dir).map(|p| p.diff(&fingerprint));
    Ok(Listing { entries, sort, fingerprint, diff, notes: Vec::new(), missing: Vec::new() })
}

/// Freeing 100k entries takes milliseconds: big listings are dropped on a
/// short-lived thread instead of the UI thread.
pub fn drop_off_thread(v: Vec<Entry>) {
    if v.len() >= 5_000 {
        std::thread::spawn(move || drop(v));
    }
}

impl Tab {
    pub fn new(loc: Location) -> Tab {
        Tab {
            loc,
            back: Vec::new(),
            forward: Vec::new(),
            view: TabView::Files,
            entries: Vec::new(),
            visible: Vec::new(),
            error: None,
            notes: Vec::new(),
            missing: Vec::new(),
            unwatched: false,
            may_watch: true,
            loading: None,
            sort_hint: Sort::default(),
            fingerprint: None,
            merged: None,
            selected: Selection::default(),
            sel_cache: RefCell::new(None),
            view_gen: 0,
            anchor: None,
            focus: None,
            filter: String::new(),
            search: None,
            rename: None,
            scroll_to: None,
            select_after_load: Vec::new(),
            rename_after_load: None,
            watcher: None,
            slow: Default::default(),
            dirty: Arc::new(AtomicBool::new(false)),
            dirty_since: None,
            band: None,
            type_ahead: (String::new(), 0.0),
            space_return: None,
            lib_folder: None,
            facets: FacetCounts::default(),
            lib_cache: None,
            changes: Vec::new(),
        }
    }

    /// The order to read the first folder in (before the first `poll`), so
    /// the worker sorts it and the window doesn't have to.
    pub fn sorted_by(mut self, sort: Sort) -> Tab {
        self.sort_hint = sort;
        self
    }

    pub fn title(&self) -> String {
        if let Some(s) = &self.search {
            return format!("Search: {}", s.query);
        }
        self.loc.title()
    }

    /// Read the folder on a background thread (slow drives and network
    /// shares don't freeze the window), and watch it for changes.
    /// Its folder couldn't be read, and is on one of these drives that came.
    pub fn waits_for(&self, new: &[PathBuf]) -> bool {
        self.error.is_some() && self.loading.is_none() && self.loc.folder().is_some_and(|f| new.iter().any(|d| f.starts_with(d)))
    }

    pub fn reload(&mut self, ctx: &egui::Context) {
        self.search = None;
        if let Location::Shelf(s) = &self.loc {
            let s = s.clone();
            self.reload_shelf(s, ctx);
            return;
        }
        let Some(dir) = self.loc.folder().map(Path::to_path_buf) else {
            self.loading = None;
            drop_off_thread(std::mem::take(&mut self.entries));
            self.fingerprint = None;
            self.visible.clear();
            self.error = None;
            self.watcher = None;
            return;
        };
        let (tx, rx) = channel();
        let c = ctx.clone();
        let d = dir.clone();
        let (sort, prev) = (self.sort_hint, self.fingerprint.clone());
        std::thread::spawn(move || {
            let res = read_listing(&d, sort, prev.as_deref());
            // Searches answered from a cached walk see this folder as it is now (hunt A A18).
            let copy = match &res {
                Ok(l) if crate::search::covered(&d) => Some(l.entries.clone()),
                _ => None,
            };
            let _ = tx.send(res);
            c.request_repaint();
            if let Some(v) = copy {
                crate::search::refresh_dir(&d, &v);
            }
        });
        self.loading = Some(rx);
        self.watch(&[dir], &[], ctx);
    }

    fn reload_shelf(&mut self, s: Shelf, ctx: &egui::Context) {
        let (tx, rx) = channel();
        let (c, dirty, slow) = (ctx.clone(), self.dirty.clone(), self.slow.clone());
        let patience = slow.patience();
        let (sort, prev) = (self.sort_hint, self.fingerprint.clone());
        let late = {
            let (c, slow) = (ctx.clone(), slow.clone());
            move || {
                if slow.answered_late(patience) {
                    dirty.store(true, Ordering::Relaxed);
                    c.request_repaint();
                }
            }
        };
        self.watch(&s.folders, &s.files, ctx);
        std::thread::spawn(move || {
            let began = std::time::Instant::now();
            let l = crate::shelf::read(&s, sort, prev.as_deref(), patience, late);
            slow.read(patience, began.elapsed());
            let _ = tx.send(Ok(l));
            c.request_repaint();
        });
        self.loading = Some(rx);
    }

    /// Watch folders and, for a shelf, single files. Starting to watch waits
    /// for the drive, so each drive gets a thread; what watched the same
    /// folders until now goes on until the new ones are ready.
    fn watch(&mut self, dirs: &[PathBuf], files: &[PathBuf], ctx: &egui::Context) {
        use crate::labels::norm_path;
        let before = self.watcher.take().map(|w| (w.dirs.clone(), w.stop()));
        self.unwatched = self.loc.shelf().is_some() && !self.may_watch;
        if self.unwatched {
            return;
        }
        // Windows says nothing when a watched folder is itself moved, deleted or
        // put back, so a shelf also watches the folders its own are in.
        let shelf = self.loc.shelf().is_some();
        let folders: HashSet<String> = dirs.iter().filter(|_| shelf).map(|d| norm_path(d)).collect();
        let single: HashSet<String> = files.iter().map(|f| norm_path(f)).collect();
        let mut all = dirs.to_vec();
        for p in dirs.iter().chain(files).filter(|_| shelf).filter_map(|d| d.parent()) {
            if !all.iter().any(|a| a == p) {
                all.push(p.to_path_buf());
            }
        }
        let about_ours = move |p: &Path| {
            let n = norm_path(p);
            folders.contains(&n) || single.contains(&n) || p.parent().is_some_and(|d| folders.contains(&norm_path(d)))
        };
        let (dirty, c) = (self.dirty.clone(), ctx.clone());
        let changed: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            dirty.store(true, Ordering::Relaxed);
            c.request_repaint_after(std::time::Duration::from_millis(350));
        });
        let tell = changed.clone();
        let on_event = Arc::new(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                if !matches!(ev.kind, notify::EventKind::Access(_)) && (!shelf || ev.paths.is_empty() || ev.paths.iter().any(|p| about_ours(p))) {
                    tell();
                }
            }
        });
        let mut drives: Vec<(String, Vec<PathBuf>)> = Vec::new();
        for d in &all {
            let k = crate::shelf::drive_of(d);
            match drives.iter_mut().find(|x| x.0 == k) {
                Some(x) => x.1.push(d.clone()),
                None => drives.push((k, vec![d.clone()])),
            }
        }
        let before = before.filter(|b| b.0 == all).map(|b| b.1).unwrap_or_default();
        let had: HashSet<String> = before.iter().map(|b| b.0.clone()).collect();
        let new = Arc::new(Watching {
            dirs: all,
            on: Default::default(),
            before: std::sync::Mutex::new(before),
            setting_up: std::sync::Mutex::new(drives.iter().map(|d| d.0.clone()).collect()),
            stop: AtomicBool::new(false),
        });
        self.watcher = Some(new.clone());
        for (drive, dirs) in drives {
            let had = had.contains(&drive);
            let (new, on_event, changed) = (new.clone(), on_event.clone(), changed.clone());
            std::thread::spawn(move || {
                use notify::Watcher;
                let began = std::time::Instant::now();
                let stopped = || new.stop.load(Ordering::SeqCst);
                let mut any = false;
                // One that's gone doesn't stop the others.
                if let Ok(mut w) = notify::recommended_watcher(move |res| on_event(res)) {
                    for d in dirs.iter().take_while(|_| !stopped()) {
                        any |= w.watch(d, notify::RecursiveMode::NonRecursive).is_ok();
                    }
                    let mut on = new.on.lock().unwrap();
                    if stopped() {
                        drop(on);
                        release(&mut w, &dirs);
                    } else {
                        on.push((drive.clone(), w));
                        new.before.lock().unwrap().retain(|b| b.0 != drive);
                    }
                }
                new.setting_up.lock().unwrap().retain(|d| *d != drive);
                // Slow, and nothing watched meanwhile: look again for what was missed.
                if any && !had && !stopped() && began.elapsed() > std::time::Duration::from_secs(1) {
                    changed();
                }
            });
        }
    }

    /// Stop watching, before `paths` move: Windows won't move or rename a
    /// folder while something below it is watched. Returns once their drives'
    /// watchers let go, or after a moment.
    pub fn let_go(&mut self, paths: &[PathBuf]) {
        let Some(w) = self.watcher.take() else { return };
        self.unwatched = true;
        self.may_watch = false; // until the app says so again
        let drives: HashSet<String> = paths.iter().map(|p| crate::shelf::drive_of(p)).collect();
        let on: Watchers = w.stop().into_iter().filter(|o| drives.contains(&o.0)).collect();
        let (tx, rx) = channel();
        // Not here: a server that's gone may never answer.
        std::thread::spawn(move || {
            for (_, mut o) in on {
                release(&mut o, &w.dirs);
            }
            let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
            while std::time::Instant::now() < until && w.setting_up.lock().unwrap().iter().any(|d| drives.contains(d)) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(std::time::Duration::from_millis(500));
    }

    /// Something below one of `paths` (see `norm_path`) is being watched.
    pub fn watches_below(&self, paths: &HashSet<String>) -> bool {
        self.watcher.as_ref().is_some_and(|w| w.dirs.iter().any(|d| d.ancestors().skip(1).any(|a| paths.contains(&crate::labels::norm_path(a)))))
    }

    /// For a shelf: whether it may be watched now. Once it may again, it's
    /// read again for what was missed.
    pub fn set_may_watch(&mut self, may: bool, ctx: &egui::Context) {
        self.may_watch = may;
        if !may && self.watcher.is_some() {
            if let Some(w) = self.watcher.take() {
                w.stop();
            }
            self.unwatched = true;
        } else if may && self.unwatched && self.search.is_none() {
            let Some(s) = self.loc.shelf().cloned() else { return };
            self.watch(&s.folders, &s.files, ctx);
            self.mark_dirty();
        }
    }

    /// Read again soon, after the listing under way.
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Pick up a finished listing, and reload after the folder changed
    /// (debounced, so a big copy doesn't reload on every file).
    pub fn poll(&mut self, ctx: &egui::Context, sort: Sort, show_hidden: bool, now: f64) -> bool {
        let mut changed = false;
        self.sort_hint = sort;
        if let Some(rx) = &self.loading {
            let res = match rx.try_recv() {
                Ok(r) => Some(r),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                // It crashed: the folder would never be read again.
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(std::io::Error::other("trees had a problem reading this folder. F5 tries again."))),
            };
            if let Some(res) = res {
                self.loading = None;
                // The worker sorted, fingerprinted and diffed: this is a swap.
                match res {
                    Ok(l) => {
                        let mut v = l.entries;
                        if l.sort != sort {
                            entries::sort_entries(&mut v, sort); // the sort changed while it read
                        }
                        // A reload of the same folder (the watcher): note what changed.
                        if let Some((added, removed, modified)) = l.diff.filter(|_| !self.entries.is_empty() && self.search.is_none()) {
                            if added + removed + modified > 0 {
                                self.changes.push(Change { at: now, added, removed, modified });
                                if self.changes.len() > 20 {
                                    self.changes.remove(0);
                                }
                            }
                        }
                        drop_off_thread(std::mem::replace(&mut self.entries, v));
                        self.fingerprint = Some(l.fingerprint);
                        self.error = None;
                        self.notes = l.notes;
                        self.missing = l.missing;
                    }
                    Err(e) => {
                        drop_off_thread(std::mem::take(&mut self.entries));
                        self.fingerprint = None;
                        self.error = Some(friendly_io(&e));
                    }
                }
                self.refilter(show_hidden);
                let fp = self.fingerprint.clone();
                let keep = |p: &Path| fp.as_ref().is_some_and(|f| f.contains(p));
                self.selected.retain(|p| keep(p));
                if !self.select_after_load.is_empty() {
                    self.selected = self.select_after_load.drain(..).filter(|p| keep(p)).collect();
                    if let Some(first) = self.visible.iter().position(|&i| self.selected.contains(&self.entries[i].path)) {
                        self.focus = Some(first);
                        self.anchor = Some(first);
                        self.scroll_to = Some(first);
                    }
                }
                if let Some(p) = self.rename_after_load.take() {
                    if keep(&p) {
                        self.start_rename(&p);
                    }
                }
                if self.focus.is_some_and(|f| f >= self.visible.len()) {
                    self.focus = None;
                }
                changed = true;
            }
        }
        if let Some(s) = &mut self.search {
            let mut new: Vec<Entry> = Vec::new();
            while let Ok(batch) = s.rx.try_recv() {
                new.extend(batch);
            }
            if !new.is_empty() {
                if s.library.is_some() {
                    for e in &new {
                        self.facets.add(&e.path, e.size);
                    }
                }
                // Results come grouped (this folder, deeper, everywhere
                // else), each group in the chosen sort.
                let origin = s.origin.clone();
                let rank = |e: &Entry| origin.as_deref().map_or(0, |o| group_rank(&e.path, o));
                let cmp = |a: &Entry, b: &Entry| rank(a).cmp(&rank(b)).then_with(|| entries::entry_cmp(a, b, sort));
                let old = std::mem::take(&mut self.entries);
                self.entries = if self.merged == Some(sort) || old.is_empty() {
                    // Already in order: merge the batch in (linear), don't re-sort.
                    entries::merge_sorted(old, new, cmp)
                } else {
                    let mut all = old;
                    all.extend(new);
                    all.sort_by(cmp);
                    all
                };
                self.merged = Some(sort);
                self.refilter(show_hidden);
                changed = true;
            }
        }
        if self.dirty.swap(false, Ordering::Relaxed) {
            self.dirty_since.get_or_insert(now);
        }
        if let Some(t) = self.dirty_since {
            if now - t > 0.3 && self.loading.is_none() && self.search.is_none() {
                self.dirty_since = None;
                self.reload(ctx);
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        changed
    }

    pub fn refilter(&mut self, show_hidden: bool) {
        // A typed search already matched; a library or a folder is filtered
        // by the box (filter tokens included, tags aside).
        let typed = self.search.as_ref().is_some_and(|s| !s.listing);
        let under = self.lib_folder.clone();
        let q = (!typed && !self.filter.trim().is_empty()).then(|| crate::query::Query::parse(&self.filter, crate::folderinfo::now_secs()));
        let q = q.filter(|q| !q.is_empty());
        // Every listing / batch swap ends here: cached selection indices are void.
        self.view_gen += 1;
        self.visible = (0..self.entries.len())
            .filter(|&i| {
                let e = &self.entries[i];
                (show_hidden || !e.hidden)
                    && q.as_ref().is_none_or(|q| q.matches_here(&crate::query::Facts {
                        name: &e.name,
                        rel_dir: Path::new(""),
                        size: if e.is_dir { 0 } else { e.size },
                        modified: e.modified.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64),
                        is_dir: e.is_dir,
                        kind: Some(e.kind),
                    }))
                    && under.as_ref().is_none_or(|u| e.path.starts_with(u))
            })
            .collect();
    }

    /// In a library: the folders holding the most matches, for narrowing.
    /// Every ancestor counts its files, so "D:\\Movies" (800 files in 800
    /// subfolders) wins over any one movie folder; a folder whose files all
    /// sit in one subfolder is left out for that subfolder. (folder, files,
    /// bytes), most files first. Cached until more results arrive.
    pub fn library_folders(&mut self, n: usize) -> Vec<(PathBuf, usize, u64)> {
        // The counts grow per batch (`poll`); picking sorts every folder, so
        // while results stream in it runs at most twice a second.
        let running = self.search.as_ref().is_some_and(|s| !s.done.load(Ordering::Relaxed));
        if let Some((fed, at, v)) = &self.lib_cache {
            if *fed == self.facets.fed || (running && at.elapsed() < std::time::Duration::from_millis(500)) {
                return v.clone();
            }
        }
        let v = self.facets.pick(n);
        self.lib_cache = Some((self.facets.fed, std::time::Instant::now(), v.clone()));
        v
    }

    pub fn resort(&mut self, sort: Sort, show_hidden: bool) {
        entries::sort_entries(&mut self.entries, sort);
        self.merged = None;
        self.refilter(show_hidden);
    }

    pub fn go(&mut self, loc: Location, ctx: &egui::Context) {
        if loc == self.loc && self.search.is_none() {
            return;
        }
        let old = std::mem::replace(&mut self.loc, loc);
        // Coming back up selects the folder we came from, like Explorer.
        let came_from = old.folder().map(Path::to_path_buf);
        self.back.push(old);
        self.forward.clear();
        self.after_move(ctx, came_from);
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty() || self.view != TabView::Files
    }

    pub fn go_back(&mut self, ctx: &egui::Context) {
        // Back from the space screens (or the tree map) is the folder you came from.
        if self.view != TabView::Files {
            self.view = TabView::Files;
            return;
        }
        // Back to the space screen you jumped from (Show on a duplicate, a big file...).
        let to_space = self.space_return.is_some_and(|n| n == self.back.len());
        if let Some(l) = self.back.pop() {
            if to_space {
                self.space_return = None;
                self.view = TabView::Space;
            }
            let old = std::mem::replace(&mut self.loc, l);
            let came_from = old.folder().map(Path::to_path_buf);
            self.forward.push(old);
            self.after_move(ctx, came_from);
        }
    }

    pub fn go_forward(&mut self, ctx: &egui::Context) {
        if let Some(l) = self.forward.pop() {
            self.view = TabView::Files;
            let old = std::mem::replace(&mut self.loc, l);
            self.back.push(old);
            self.after_move(ctx, None);
        }
    }

    /// A shelf was changed (or deleted: None): everywhere this tab has it.
    /// True when it's what the tab shows.
    pub fn shelf_changed(&mut self, id: u64, now: Option<&Shelf>) -> bool {
        let is = |l: &Location| l.shelf().is_some_and(|s| s.id == id);
        for list in [&mut self.back, &mut self.forward] {
            match now {
                Some(s) => list.iter_mut().filter(|l| is(l)).for_each(|l| *l = Location::Shelf(s.clone())),
                None => list.retain(|l| !is(l)),
            }
        }
        let here = is(&self.loc);
        if here {
            self.loc = now.map_or(Location::Computer, |s| Location::Shelf(s.clone()));
            if self.lib_folder.as_ref().is_some_and(|f| !now.is_some_and(|s| s.holds(f))) {
                self.lib_folder = None;
            }
        }
        here
    }

    pub fn go_up(&mut self, ctx: &egui::Context) {
        match &self.loc {
            Location::Folder(p) => match p.parent() {
                Some(parent) => self.go(Location::Folder(parent.to_path_buf()), ctx),
                None => self.go(Location::Computer, ctx),
            },
            Location::Shelf(_) => self.go(Location::Computer, ctx),
            Location::Computer => {}
        }
    }

    fn after_move(&mut self, ctx: &egui::Context, came_from: Option<PathBuf>) {
        self.selected.clear();
        self.anchor = None;
        self.focus = None;
        self.filter.clear();
        self.rename = None;
        drop_off_thread(std::mem::take(&mut self.entries));
        self.fingerprint = None;
        self.visible.clear();
        self.changes.clear();
        self.notes.clear();
        self.missing.clear();
        self.slow = Default::default();
        self.lib_folder = None;
        self.scroll_to = Some(0);
        if let (Some(from), Some(here)) = (came_from, self.loc.folder()) {
            if from.parent() == Some(here) {
                self.select_after_load = vec![from];
            }
        }
        self.reload(ctx);
    }

    pub fn visible_entry(&self, vi: usize) -> Option<&Entry> {
        self.visible.get(vi).and_then(|&i| self.entries.get(i))
    }

    /// What `sel_cache` is valid for: the selection, the listing (address and
    /// length), in-place re-sorts, and which entries are shown in what order.
    fn sel_key(&self) -> (u64, u64, usize, usize, u64) {
        (self.selected.gen(), self.view_gen, self.entries.as_ptr() as usize, self.entries.len(), hash_indices(&self.visible))
    }

    fn with_sel<R>(&self, f: impl FnOnce(&SelCache) -> R) -> R {
        let key = self.sel_key();
        let mut c = self.sel_cache.borrow_mut();
        if c.as_ref().is_none_or(|c| c.key != key) {
            let idx: Vec<usize> = if self.selected.is_empty() {
                Vec::new()
            } else {
                self.visible.iter().copied().filter(|&i| self.selected.contains(&self.entries[i].path)).collect()
            };
            let mut stats = SelStats { count: idx.len(), ..Default::default() };
            for &i in &idx {
                let e = &self.entries[i];
                if !e.is_dir {
                    stats.files += 1;
                    stats.bytes += e.size;
                }
            }
            *c = Some(SelCache { key, idx, stats });
        }
        f(c.as_ref().unwrap())
    }

    /// The selected entries, in list order. Cached: the full scan only runs
    /// when the selection or the list changed.
    pub fn selected_entries(&self) -> Vec<&Entry> {
        self.with_sel(|c| c.idx.iter().map(|&i| &self.entries[i]).collect())
    }

    pub fn selection_stats(&self) -> SelStats {
        self.with_sel(|c| c.stats)
    }

    /// The one selected entry, if exactly one is selected (and shown).
    pub fn single_selected(&self) -> Option<&Entry> {
        self.with_sel(|c| (c.idx.len() == 1).then(|| c.idx[0])).map(|i| &self.entries[i])
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        self.selected_entries().into_iter().map(|e| e.path.clone()).collect()
    }

    /// Click selection with Ctrl / Shift, the way Explorer does it.
    pub fn click(&mut self, vi: usize, ctrl: bool, shift: bool) {
        let Some(path) = self.visible_entry(vi).map(|e| e.path.clone()) else { return };
        if shift {
            let a = self.anchor.unwrap_or(vi);
            let (lo, hi) = if a <= vi { (a, vi) } else { (vi, a) };
            if !ctrl {
                self.selected.clear();
            }
            for i in lo..=hi {
                if let Some(e) = self.visible_entry(i) {
                    self.selected.insert(e.path.clone());
                }
            }
        } else if ctrl {
            if !self.selected.remove(&path) {
                self.selected.insert(path);
            }
            self.anchor = Some(vi);
        } else {
            self.selected.clear();
            self.selected.insert(path);
            self.anchor = Some(vi);
        }
        self.focus = Some(vi);
    }

    /// Keyboard move: select the new spot (or extend with Shift).
    pub fn move_focus(&mut self, to: usize, shift: bool) {
        if self.visible.is_empty() {
            return;
        }
        let to = to.min(self.visible.len() - 1);
        if shift {
            let a = self.anchor.unwrap_or(self.focus.unwrap_or(to));
            self.anchor = Some(a);
            self.selected.clear();
            let (lo, hi) = if a <= to { (a, to) } else { (to, a) };
            for i in lo..=hi {
                if let Some(e) = self.visible_entry(i) {
                    self.selected.insert(e.path.clone());
                }
            }
            self.focus = Some(to);
        } else {
            self.click(to, false, false);
        }
        self.scroll_to = Some(to);
    }

    pub fn select_all(&mut self) {
        self.selected = self.visible.iter().map(|&i| self.entries[i].path.clone()).collect();
    }

    pub fn invert_selection(&mut self) {
        let all: HashSet<PathBuf> = self.visible.iter().map(|&i| self.entries[i].path.clone()).collect();
        self.selected = all.difference(&self.selected.set).cloned().collect();
    }

    pub fn start_rename(&mut self, path: &Path) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.rename = Some(Rename { path: path.to_path_buf(), text: name, fresh: true });
        self.selected = [path.to_path_buf()].into();
        if let Some(vi) = self.visible.iter().position(|&i| self.entries[i].path == path) {
            self.focus = Some(vi);
            self.scroll_to = Some(vi);
        }
    }

    /// Type-ahead: typing a name's first letters jumps to it.
    pub fn type_ahead(&mut self, text: &str, now: f64) {
        if now - self.type_ahead.1 > 1.0 {
            self.type_ahead.0.clear();
        }
        self.type_ahead.0.push_str(&text.to_lowercase());
        self.type_ahead.1 = now;
        let q = self.type_ahead.0.clone();
        let start = self.focus.map(|f| if q.chars().count() == 1 { f + 1 } else { f }).unwrap_or(0);
        let n = self.visible.len();
        for k in 0..n {
            let vi = (start + k) % n;
            if self.visible_entry(vi).is_some_and(|e| e.name.to_lowercase().starts_with(&q)) {
                self.move_focus(vi, false);
                return;
            }
        }
    }

    /// Show a fixed list of files (a finished "search" nobody typed).
    pub fn show_list(&mut self, title: String, list: Vec<Entry>) {
        let (_tx, rx) = channel();
        let n = list.len() as u64;
        drop_off_thread(std::mem::replace(&mut self.entries, list));
        self.fingerprint = None;
        self.search = Some(Search {
            query: title,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            done: Arc::new(AtomicBool::new(true)),
            scanned: Arc::new(std::sync::atomic::AtomicU64::new(n)),
            took_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            capped: Arc::new(AtomicBool::new(false)),
            library: None,
            listing: false,
            origin: None,
            everywhere: false,
        });
    }

    /// Search this folder and everything below it, or every drive (`roots`)
    /// on This PC or with `everywhere`. See `search.rs` and `query.rs`.
    pub fn start_search(&mut self, query: String, m: crate::search::Matcher, everywhere: bool, ctx: &egui::Context, roots: &[PathBuf]) {
        let here = self.loc.folder().map(Path::to_path_buf);
        let scope = if everywhere { None } else { here.clone() };
        if scope.is_none() && roots.is_empty() && (everywhere || self.loc.shelf().is_none()) {
            return;
        }
        let shelf = self.loc.shelf().filter(|_| !everywhere).cloned();
        let scope_all = scope.is_none() && shelf.is_none();
        // Results always show in the file list: a search typed while the
        // space screen or the tree map is up mustn't stay hidden under it.
        self.view = TabView::Files;
        // Narrowed to one of a shelf's folders: the results aren't.
        self.lib_folder = None;
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let p = match &shelf {
            Some(s) => crate::search::start_shelf(m, s.clone(), tx, cancel.clone(), ctx.clone()),
            None => crate::search::start_with(m, scope, roots, tx, cancel.clone(), ctx.clone()),
        };
        // A folder still being read mustn't land on top of the results.
        self.loading = None;
        drop_off_thread(std::mem::take(&mut self.entries));
        self.fingerprint = None;
        self.visible.clear();
        self.selected.clear();
        self.focus = None;
        self.error = None;
        self.search = Some(Search { query, rx, cancel, done: p.done, scanned: p.scanned, took_ms: p.took_ms, capped: p.capped, library: None, listing: false, origin: here, everywhere: scope_all });
    }

    /// Every file below this tab's folder in one flat list, which the box
    /// filters and the columns sort like a folder ("Open whole subtree").
    pub fn start_subtree(&mut self, ctx: &egui::Context) {
        let Some(dir) = self.loc.folder().map(Path::to_path_buf) else { return };
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let p = crate::search::start_with(crate::search::Matcher::all_files(), Some(dir.clone()), &[], tx, cancel.clone(), ctx.clone());
        // A folder still being read mustn't land on top of the results.
        self.loading = None;
        drop_off_thread(std::mem::take(&mut self.entries));
        self.fingerprint = None;
        self.visible.clear();
        self.selected.clear();
        self.focus = None;
        self.error = None;
        self.filter.clear();
        self.lib_folder = None;
        let title = format!("Everything in {}", self.loc.title());
        self.search = Some(Search { query: title, rx, cancel, done: p.done, scanned: p.scanned, took_ms: p.took_ms, capped: p.capped, library: None, listing: true, origin: None, everywhere: false });
    }

    /// Every file of `kind` on every drive (`roots`), as a list you can
    /// narrow by folder and filter by name.
    pub fn start_library(&mut self, kind: entries::Kind, title: &str, ctx: &egui::Context, roots: &[PathBuf]) {
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let p = crate::search::start_with(crate::search::Matcher::of_kind(kind), None, roots, tx, cancel.clone(), ctx.clone());
        self.loc = Location::Computer;
        // A folder still being read mustn't land on top of the results.
        self.loading = None;
        drop_off_thread(std::mem::take(&mut self.entries));
        self.fingerprint = None;
        self.visible.clear();
        self.selected.clear();
        self.focus = None;
        self.error = None;
        self.filter.clear();
        self.lib_folder = None;
        self.facets = FacetCounts::default();
        self.lib_cache = None;
        self.search = Some(Search { query: title.to_string(), rx, cancel, done: p.done, scanned: p.scanned, took_ms: p.took_ms, capped: p.capped, library: Some(kind), listing: true, origin: None, everywhere: true });
    }
}

/// Where a search result sits from the folder the search started in:
/// 0 directly inside, 1 deeper, 2 somewhere else.
pub fn group_rank(path: &Path, origin: &Path) -> u8 {
    match path.parent() {
        Some(p) if p == origin => 0,
        _ if path.starts_with(origin) => 1,
        _ => 2,
    }
}

/// See `Tab::library_folders`.
#[cfg(test)]
pub fn folder_facets<'a>(files: impl Iterator<Item = (&'a Path, u64)>, n: usize) -> Vec<(PathBuf, usize, u64)> {
    let mut f = FacetCounts::default();
    for (p, size) in files {
        f.add(p, size);
    }
    f.pick(n)
}

pub fn friendly_io(e: &std::io::Error) -> String {
    // Rust calls the first and the last of these "not found" too.
    #[cfg(windows)]
    match e.raw_os_error() {
        Some(53 | 59 | 64 | 121 | 1231 | 1232) => return "The computer it's on isn't answering. It may be off, asleep or on another network.".into(),
        Some(67) => return "That computer doesn't share a folder by this name.".into(),
        _ => {}
    }
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => "You don't have permission to open this folder.".into(),
        std::io::ErrorKind::NotConnected => "The drive it's on isn't there. Plug it in and the folder shows up here.".into(),
        std::io::ErrorKind::NotFound => "This folder doesn't exist (anymore).".into(),
        _ => format!("Couldn't open this folder: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_computer_thats_off_isnt_a_missing_folder() {
        let says = |c| friendly_io(&std::io::Error::from_raw_os_error(c));
        for c in [53, 59, 64, 121, 1231, 1232] {
            assert!(says(c).contains("isn't answering"), "{c}: {}", says(c));
        }
        assert!(says(67).contains("doesn't share"));
        assert!(says(2).contains("doesn't exist") && says(3).contains("doesn't exist") && says(5).contains("permission"));
    }

    #[test]
    fn a_folder_above_a_shelf_folder_can_be_renamed_once_let_go() {
        let d = std::env::temp_dir().join(format!("trees-letgo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("up/in")).unwrap();
        let s = crate::shelf::Shelf { id: 7, name: "S".into(), folders: vec![d.join("up/in")], ..Default::default() };
        let ctx = egui::Context::default();
        for i in 0..5 {
            let mut t = Tab::new(Location::Shelf(s.clone()));
            t.reload(&ctx);
            let began = std::time::Instant::now();
            while t.watcher.as_ref().is_some_and(|w| !w.ready()) && began.elapsed().as_secs() < 10 {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let key = |p: &str| HashSet::from([crate::labels::norm_path(&d.join(p))]);
            assert!(t.watches_below(&key("up")) && !t.watches_below(&key("up/in/x")));
            t.let_go(&[d.join("up")]);
            assert!(t.unwatched && t.watcher.is_none());
            std::fs::rename(d.join("up"), d.join("moved")).unwrap_or_else(|e| panic!("round {i}: {e}"));
            std::fs::rename(d.join("moved"), d.join("up")).unwrap();
            // Let go while it's still being set up, too.
            t.set_may_watch(true, &ctx);
            assert!(t.watcher.is_some() && !t.unwatched && t.dirty.load(Ordering::Relaxed));
            t.let_go(&[d.join("up")]);
            std::fs::rename(d.join("up"), d.join("moved")).unwrap_or_else(|e| panic!("early, round {i}: {e}"));
            std::fs::rename(d.join("moved"), d.join("up")).unwrap();
            // Off screen: not watched, whatever reloads it.
            t.set_may_watch(false, &ctx);
            t.reload(&ctx);
            assert!(t.watcher.is_none() && t.unwatched);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn shelves_are_saved_by_number_and_removed_ones_dont_come_back() {
        let s = crate::shelf::Shelf { id: 7, name: "S".into(), ..Default::default() };
        let p = Location::Shelf(s.clone()).saved().unwrap();
        assert_eq!(Location::saved_shelf(&p, &[s.clone()]), Some(Location::Shelf(s)));
        assert_eq!(Location::saved_shelf(&p, &[]), None);
        assert_eq!(Location::saved_shelf(Path::new("/x/shelf:7"), &[]), None);
        assert_eq!(Location::Computer.saved(), None);
    }

    #[test]
    fn a_shelf_sees_its_folder_go_and_come_back() {
        let d = std::env::temp_dir().join(format!("trees-shelf-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("a")).unwrap();
        std::fs::create_dir_all(d.join("other")).unwrap();
        std::fs::write(d.join("a/x.txt"), "x").unwrap();
        let ctx = egui::Context::default();
        let mut t = Tab::new(Location::Shelf(crate::shelf::Shelf { name: "S".into(), folders: vec![d.join("a")], ..Default::default() }));
        let wait = |what: &str, done: &mut dyn FnMut() -> bool| {
            let t0 = std::time::Instant::now();
            while !done() {
                assert!(t0.elapsed() < std::time::Duration::from_secs(20), "{what}");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        let read = |t: &mut Tab| {
            t.reload(&ctx);
            wait("read", &mut || { t.poll(&ctx, Sort::default(), false, 0.0); t.loading.is_none() });
            wait("watched", &mut || t.watcher.as_ref().is_some_and(|w| w.ready()));
            std::thread::sleep(std::time::Duration::from_millis(300));
            t.dirty.store(false, Ordering::Relaxed);
        };
        read(&mut t);
        assert_eq!(t.entries.len(), 1);
        // Something else beside it is no reason to read again.
        std::fs::write(d.join("other.txt"), "x").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!t.dirty.load(Ordering::Relaxed));
        std::fs::rename(d.join("a"), d.join("gone")).unwrap();
        wait("saw it go", &mut || t.dirty.load(Ordering::Relaxed));
        read(&mut t);
        assert_eq!((t.entries.len(), t.notes.len()), (0, 1));
        std::fs::rename(d.join("gone"), d.join("a")).unwrap();
        wait("saw it come back", &mut || t.dirty.load(Ordering::Relaxed));
        read(&mut t);
        assert_eq!((t.entries.len(), t.notes.len()), (1, 0));
        let _ = std::fs::remove_dir_all(&d);
    }

    fn tab_with(names: &[&str]) -> Tab {
        let mut t = Tab::new(Location::Computer);
        t.entries = names
            .iter()
            .map(|n| Entry {
                path: PathBuf::from(format!("/x/{n}")),
                name: n.to_string(),
                is_dir: false,
                size: 1,
                modified: None,
                created: None,
                hidden: n.starts_with('.'),
                readonly: false,
                is_link: false,
                cloud: false,
                ext: entries::ext_of(n),
                kind: entries::kind_of(&entries::ext_of(n), false),
            })
            .collect();
        t.refilter(false);
        t
    }

    /// A slow folder that finishes after a search or library list started
    /// must not replace the results.
    #[test]
    fn late_folder_listing_does_not_replace_results() {
        let ctx = egui::Context::default();
        let dir = std::env::temp_dir().join(format!("trees-late-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let start: [fn(&mut Tab, &egui::Context, &Path); 3] = [
            |t, c, _| t.start_subtree(c),
            |t, c, d| t.start_search("a".into(), crate::search::Matcher::all_files(), false, c, &[d.to_path_buf()]),
            |t, c, d| t.start_library(entries::Kind::Video, "All videos", c, &[d.to_path_buf()]),
        ];
        for go in start {
            let mut t = Tab::new(Location::Folder(dir.clone()));
            let (_tx, rx) = channel();
            t.loading = Some(rx);
            go(&mut t, &ctx, &dir);
            assert!(t.search.is_some() && t.loading.is_none());
        }
        let mut t = Tab::new(Location::Computer);
        let (_tx, rx) = channel();
        t.loading = Some(rx);
        t.reload(&ctx);
        assert!(t.loading.is_none(), "This PC");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A drive that's plugged in again fills the tabs that were kept for it.
    #[test]
    fn a_tab_is_read_again_when_its_drive_is_back() {
        let dir = std::env::temp_dir().join(format!("trees-tab-back-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = egui::Context::default();
        let mut t = Tab::new(Location::Folder(dir.join("films")));
        let read = |t: &mut Tab| {
            t.reload(&ctx);
            let began = std::time::Instant::now();
            while t.loading.is_some() {
                assert!(began.elapsed() < std::time::Duration::from_secs(20));
                t.poll(&ctx, Sort::default(), false, 0.0);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let drive = [dir.clone()];
        assert!(!t.waits_for(&drive), "not read yet");
        read(&mut t);
        assert!(t.error.is_some() && t.waits_for(&drive));
        assert!(!t.waits_for(&[]) && !t.waits_for(&[dir.join("other")]), "another drive");
        std::fs::create_dir_all(dir.join("films/new")).unwrap();
        read(&mut t);
        assert!(t.error.is_none() && t.entries.len() == 1 && !t.waits_for(&drive));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Its sender is gone without an answer.
    #[test]
    fn a_reading_that_crashed_isnt_still_going() {
        let ctx = egui::Context::default();
        let mut t = Tab::new(Location::Folder(std::env::temp_dir()));
        t.loading = Some(channel().1);
        assert!(t.poll(&ctx, Sort::default(), false, 0.0));
        assert!(t.loading.is_none() && t.error.as_deref().is_some_and(|e| e.contains("F5 tries again")), "{:?}", t.error);
    }

    #[test]
    fn first_listing_is_sorted_the_saved_way_on_the_worker() {
        let ctx = egui::Context::default();
        let dir = std::env::temp_dir().join(format!("trees-first-sort-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), vec![0u8; 1]).unwrap();
        std::fs::write(dir.join("b.txt"), vec![0u8; 50]).unwrap();
        let sort = Sort { key: entries::SortKey::Size, descending: true, folders_first: true };
        let mut t = Tab::new(Location::Folder(dir.clone())).sorted_by(sort);
        t.reload(&ctx);
        let got = t.loading.take().unwrap().recv().unwrap().unwrap();
        assert!(got.sort == sort && got.entries[0].name == "b.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_facets_pick_meaningful_folders() {
        let files: Vec<PathBuf> = (0..5)
            .map(|i| PathBuf::from(format!("/d/Movies/Film {i}/film{i}.mkv")))
            .chain((0..3).map(|i| PathBuf::from(format!("/home/g/Videos/clip{i}.mp4"))))
            .collect();
        let f = folder_facets(files.iter().map(|p| (p.as_path(), 10)), 10);
        let names: Vec<_> = f.iter().map(|x| x.0.display().to_string()).collect();
        assert_eq!(names[0], "/d/Movies");
        assert_eq!(f[0].1, 5);
        // /home/g/Videos, not /home or /home/g (same three files).
        assert_eq!(names[1], "/home/g/Videos");
        assert_eq!(f.len(), 2 + 0, "{names:?}");
    }

    #[test]
    fn click_ctrl_shift_selection() {
        let mut t = tab_with(&["a", "b", "c", "d", "e"]);
        t.click(1, false, false);
        t.click(3, false, true);
        let mut s: Vec<_> = t.selected_paths().into_iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        s.sort();
        assert_eq!(s, ["b", "c", "d"]);
        t.click(0, true, false);
        assert_eq!(t.selected.len(), 4);
        t.click(0, true, false);
        assert_eq!(t.selected.len(), 3);
        t.invert_selection();
        assert_eq!(t.selected.len(), 2);
    }

    #[test]
    fn hidden_and_filter() {
        let mut t = tab_with(&[".git", "alpha", "beta"]);
        assert_eq!(t.visible.len(), 2);
        t.refilter(true);
        assert_eq!(t.visible.len(), 3);
        t.filter = "al".into();
        t.refilter(true);
        assert_eq!(t.visible.len(), 1);
    }

    #[test]
    fn filter_tokens_filter_a_listing_and_results_group() {
        let mut t = tab_with(&["alpha.mkv", "beta.txt", "gamma"]);
        t.filter = "type:video".into();
        t.refilter(true);
        assert_eq!(t.visible.len(), 1);
        t.filter = "-alpha".into();
        t.refilter(true);
        assert_eq!(t.visible.len(), 3, "a lone -word filters nothing");
        let o = Path::new("/home/me");
        assert_eq!(group_rank(Path::new("/home/me/a.txt"), o), 0);
        assert_eq!(group_rank(Path::new("/home/me/x/a.txt"), o), 1);
        assert_eq!(group_rank(Path::new("/srv/a.txt"), o), 2);
    }

    #[test]
    fn type_ahead_finds_names() {
        let mut t = tab_with(&["apple", "banana", "blueberry", "cherry"]);
        t.type_ahead("b", 0.0);
        assert_eq!(t.focus, Some(1));
        t.type_ahead("l", 0.2);
        assert_eq!(t.focus, Some(2));
        t.type_ahead("c", 5.0);
        assert_eq!(t.focus, Some(3));
    }

    #[test]
    fn path_hash_agrees_with_path_equality() {
        assert_eq!(path_hash(Path::new("x/a.txt")), path_hash(Path::new("x//a.txt")));
        assert_ne!(path_hash(Path::new("x/a.txt")), path_hash(Path::new("x/b.txt")));
        if cfg!(windows) {
            assert_eq!(path_hash(Path::new("C:/x/a.txt")), path_hash(Path::new(r"C:\x\a.txt")));
        }
    }

    #[test]
    fn fingerprint_diff_matches_listing_diff() {
        let mk = |names: &[(&str, u64)]| -> Vec<Entry> {
            names
                .iter()
                .map(|(n, m)| {
                    let mut e = crate::perfbench::fake_entries(1).remove(0);
                    e.path = PathBuf::from(format!("/d/{n}"));
                    e.name = n.to_string();
                    e.modified = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(*m));
                    e
                })
                .collect()
        };
        let old = mk(&[("a", 1), ("b", 1), ("c", 1), ("d", 1)]);
        let new = mk(&[("b", 1), ("c", 2), ("e", 1), ("f", 1), ("d", 1)]);
        let d = Path::new("/d");
        let (fo, fnew) = (Fingerprint::of(d, &old), Fingerprint::of(d, &new));
        assert_eq!(fo.diff(&fnew), diff_listing(&old, &new));
        assert_eq!(fo.diff(&fnew), (2, 1, 1));
        assert!(fnew.contains(Path::new("/d/e")) && !fnew.contains(Path::new("/d/a")));
        let big = crate::perfbench::fake_entries(20_000);
        let mut big2 = big[500..].to_vec();
        big2[0].modified = None;
        assert_eq!(Fingerprint::of(d, &big).diff(&Fingerprint::of(d, &big2)), diff_listing(&big, &big2));
    }

    /// A listing lands without the UI thread sorting it; the worker's sort,
    /// the watcher diff and the kept selection all still work.
    #[test]
    fn reload_sorts_on_the_worker_and_keeps_selection() {
        let dir = std::env::temp_dir().join(format!("trees-tab-reload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["ep10.mkv", "ep2.mkv", "ep1.mkv"] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let ctx = egui::Context::default();
        let mut t = Tab::new(Location::Computer);
        crate::perfbench::open_in_tab(&mut t, &ctx, &dir, false);
        let names: Vec<&str> = t.visible.iter().map(|&i| t.entries[i].name.as_str()).collect();
        assert_eq!(names, ["ep1.mkv", "ep2.mkv", "ep10.mkv"]);
        t.selected.insert(dir.join("ep2.mkv"));
        t.selected.insert(dir.join("ep1.mkv"));
        std::fs::remove_file(dir.join("ep1.mkv")).unwrap();
        std::fs::write(dir.join("ep3.mkv"), b"x").unwrap();
        crate::perfbench::open_in_tab(&mut t, &ctx, &dir, true);
        assert_eq!(t.selected.iter().collect::<Vec<_>>(), [&dir.join("ep2.mkv")]);
        let last = t.changes.last().copied().unwrap();
        assert_eq!((last.added, last.removed), (1, 1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Batches merged into search results give exactly the order the old
    /// "append everything, sort, then group" gave.
    #[test]
    fn search_batches_merge_like_a_full_sort() {
        use std::sync::atomic::AtomicU64;
        let origin = PathBuf::from("/o");
        let mut all = crate::perfbench::fake_entries(3000);
        for (i, e) in all.iter_mut().enumerate() {
            e.path = match i % 3 {
                0 => origin.join(&e.name),
                1 => origin.join("deep").join(&e.name),
                _ => PathBuf::from("/elsewhere").join(&e.name),
            };
            if i % 7 == 0 {
                e.name = "same name.txt".into(); // ties must keep arrival order
                e.size = 5;
            }
        }
        let ctx = egui::Context::default();
        for sort in [Sort::default(), Sort { key: entries::SortKey::Size, descending: true, folders_first: true }, Sort { key: entries::SortKey::Type, descending: false, folders_first: false }] {
            let (tx, rx) = channel();
            let mut t = Tab::new(Location::Computer);
            t.search = Some(Search {
                query: "q".into(),
                rx,
                cancel: Arc::new(AtomicBool::new(false)),
                done: Arc::new(AtomicBool::new(false)),
                scanned: Arc::new(AtomicU64::new(0)),
                took_ms: Arc::new(AtomicU64::new(0)),
                capped: Arc::new(AtomicBool::new(false)),
                library: None,
                listing: false,
                origin: Some(origin.clone()),
                everywhere: false,
            });
            for chunk in all.chunks(250) {
                tx.send(chunk.to_vec()).unwrap();
                t.poll(&ctx, sort, true, 0.0);
            }
            let mut want = all.clone();
            entries::sort_entries(&mut want, sort);
            want.sort_by_key(|e| group_rank(&e.path, &origin));
            let got: Vec<&Path> = t.entries.iter().map(|e| e.path.as_path()).collect();
            let want: Vec<&Path> = want.iter().map(|e| e.path.as_path()).collect();
            assert_eq!(got, want, "{sort:?}");
        }
    }

    #[test]
    fn listing_diff_counts_changes() {
        let a = tab_with(&["a", "b", "c"]).entries;
        let mut b = tab_with(&["b", "c", "d", "e"]).entries;
        b[0].modified = Some(std::time::UNIX_EPOCH);
        assert_eq!(diff_listing(&a, &b), (2, 1, 1));
        assert_eq!(diff_listing(&a, &a), (0, 0, 0));
    }

    #[test]
    fn shift_arrows_extend() {
        let mut t = tab_with(&["a", "b", "c", "d"]);
        t.move_focus(1, false);
        t.move_focus(2, true);
        t.move_focus(3, true);
        assert_eq!(t.selected.len(), 3);
        t.move_focus(0, false);
        assert_eq!(t.selected.len(), 1);
    }

    #[test]
    fn selection_cache_follows_every_change() {
        let mut t = tab_with(&["a", "b", "c", "d"]);
        for e in &mut t.entries {
            e.size = 10;
        }
        t.entries[3].is_dir = true;
        t.refilter(false);
        t.click(0, false, false);
        assert_eq!(t.selection_stats(), SelStats { count: 1, files: 1, bytes: 10 });
        assert_eq!(t.single_selected().unwrap().name, "a");
        // Same size selection, different item: still right.
        t.click(1, false, false);
        assert_eq!(t.single_selected().unwrap().name, "b");
        t.select_all();
        assert_eq!(t.selection_stats(), SelStats { count: 4, files: 3, bytes: 30 });
        assert!(t.single_selected().is_none());
        // The filter hides some: only shown items count.
        t.filter = "a".into();
        t.refilter(false);
        assert_eq!(t.selection_stats().count, 1);
        // A re-sort in place moves indices; the answer follows the paths.
        t.filter.clear();
        t.refilter(false);
        t.click(0, false, false);
        let before = t.single_selected().unwrap().path.clone();
        t.entries.reverse();
        t.refilter(false);
        assert_eq!(t.single_selected().unwrap().path, before);
        t.selected.clear();
        assert_eq!(t.selection_stats(), SelStats::default());
    }

    #[test]
    fn facets_fed_in_batches_match_one_pass() {
        let files: Vec<PathBuf> = (0..40).map(|i| PathBuf::from(format!("/v/Shows/S{}/e{i}.mkv", i % 4))).chain((0..7).map(|i| PathBuf::from(format!("/w/clips/c{i}.mp4")))).collect();
        let whole = folder_facets(files.iter().map(|p| (p.as_path(), 5)), 14);
        let mut f = FacetCounts::default();
        for chunk in files.chunks(9) {
            for p in chunk {
                f.add(p, 5);
            }
        }
        assert_eq!(f.fed, files.len());
        assert_eq!(f.pick(14), whole);
        assert_eq!(whole[0], (PathBuf::from("/v/Shows"), 40, 200));
    }
}
