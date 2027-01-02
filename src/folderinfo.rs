//! What's in a folder, summed up: size, counts, the mix of file types, the
//! newest change, what kind of folder it is (a git repo, photos, videos...),
//! a few thumbnails' worth of media and its biggest items. Folder faces, the
//! hover peek, the details columns and the insights panel all read it.
//!
//! Light by design: summaries are worked out on two background threads, only
//! for folders someone is looking at (what's on screen asks again each
//! frame; anything that scrolls away is cancelled), and each walk stops after
//! a budget of entries and time, marking the result partial. When a saved
//! space scan covers the folder, its exact totals replace the walk's. Cached
//! by path and invalidated by the folder's modified time, like quick rescans.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::entries::{self, Kind};

/// A walk stops after this many entries...
pub const MAX_ENTRIES: u64 = 30_000;
/// ...or this long, whichever comes first.
pub const MAX_TIME_MS: u64 = 1_200;
const WORKERS: usize = 2;
/// Summaries kept in memory; the least recently wanted go first.
const MAX_CACHED: usize = 3_000;
const MEDIA_KEEP: usize = 4;
const FIRST_KEEP: usize = 8;
const BIGGEST_KEEP: usize = 6;

/// What a folder is, judged from its markers and its mix of files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FolderKind {
    Repo,
    Code,
    Videos,
    Photos,
    Music,
    Docs,
    Downloads,
    Generic,
}

impl FolderKind {
    pub const ALL: [FolderKind; 8] = [FolderKind::Repo, FolderKind::Code, FolderKind::Videos, FolderKind::Photos, FolderKind::Music, FolderKind::Docs, FolderKind::Downloads, FolderKind::Generic];

    pub fn label(self) -> &'static str {
        match self {
            FolderKind::Repo => "Git repo",
            FolderKind::Code => "Code project",
            FolderKind::Videos => "Videos",
            FolderKind::Photos => "Photos",
            FolderKind::Music => "Music",
            FolderKind::Docs => "Documents",
            FolderKind::Downloads => "Downloads",
            FolderKind::Generic => "Folder",
        }
    }
}

/// One file type's share of a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypeShare {
    pub kind: Kind,
    pub files: u64,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Summary {
    /// Everything below the folder (as far as the walk got, unless `from_scan`).
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    /// Directly inside.
    pub direct_files: u64,
    pub direct_dirs: u64,
    /// Newest modified time below (unix seconds; 0 = unknown).
    pub newest: i64,
    /// Every file type seen, biggest first.
    pub types: Vec<TypeShare>,
    /// (extension, files, bytes), biggest first, a handful.
    pub exts: Vec<(String, u64, u64)>,
    pub kind: FolderKind,
    /// The checked-out branch (or short commit) when this is a git repo.
    pub git: Option<String>,
    /// A few images and videos for the peek face, ones directly inside first.
    pub media: Vec<PathBuf>,
    /// Images and videos seen in all.
    pub media_count: u64,
    /// The first few items directly inside: (name, is folder), folders first.
    pub first: Vec<(String, bool)>,
    /// The biggest items directly inside: (path, bytes, is folder).
    pub biggest: Vec<(PathBuf, u64, bool)>,
    /// Files changed per month over the last year, oldest first (this month last).
    pub activity: [u32; 12],
    /// The walk stopped at its budget: counts are "at least".
    pub partial: bool,
    /// Totals came from a saved space scan.
    pub from_scan: bool,
    /// Couldn't be read at all: the numbers are 0 then, and mean nothing.
    pub denied: bool,
    /// Folders further in that couldn't be read: what's in them isn't counted.
    pub unread: u64,
}

impl Default for FolderKind {
    fn default() -> Self {
        FolderKind::Generic
    }
}

impl Summary {
    pub fn top_by_size(&self, n: usize) -> Vec<TypeShare> {
        let mut v = self.types.clone();
        v.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(b.files.cmp(&a.files)));
        v.truncate(n);
        v
    }

    pub fn top_by_count(&self, n: usize) -> Vec<TypeShare> {
        let mut v = self.types.clone();
        v.sort_by(|a, b| b.files.cmp(&a.files).then(b.bytes.cmp(&a.bytes)));
        v.truncate(n);
        v
    }

    /// Items directly inside.
    pub fn items(&self) -> u64 {
        self.direct_files + self.direct_dirs
    }

    /// "1,204 files" or "at least 30,000 files".
    pub fn files_label(&self) -> String {
        let n = self.files;
        let s = format!("{} file{}", group(n), if n == 1 { "" } else { "s" });
        if self.partial && !self.from_scan { format!("{s}+") } else { s }
    }

    pub fn size_label(&self) -> String {
        let s = entries::human_size(self.bytes);
        if self.partial && !self.from_scan { format!("{s}+") } else { s }
    }

    /// Plain text for the clipboard (readable) ...
    pub fn to_text(&self, path: &Path) -> String {
        if self.unknown() {
            return format!("{}\n{UNKNOWN}\n", path.display());
        }
        let mut s = format!("{}\n{} ({}), {} in {} folders\n", path.display(), self.size_label(), self.kind.label(), self.files_label(), group(self.dirs));
        for t in self.top_by_size(6) {
            s.push_str(&format!("  {:<10} {:>6} files  {}\n", kind_label(t.kind), group(t.files), entries::human_size(t.bytes)));
        }
        if self.newest > 0 {
            s.push_str(&format!("Last change: {}\n", ago(self.newest, now_secs())));
        }
        if let Some(b) = &self.git {
            s.push_str(&format!("Git branch: {b}\n"));
        }
        if self.partial && !self.from_scan {
            s.push_str("(counted part of it; totals are at least this)\n");
        }
        if let Some(u) = self.unread_label() {
            s.push_str(&format!("({u})\n"));
        }
        s
    }

    /// Nothing is known about what's in it, also not from a space scan.
    pub fn unknown(&self) -> bool {
        self.denied && !self.from_scan
    }

    /// "3 folders in it couldn't be read, and aren't counted"
    pub fn unread_label(&self) -> Option<String> {
        let n = self.unread;
        (n > 0 && !self.from_scan).then(|| format!("{} folder{} in it couldn't be read, and {} counted", group(n), if n == 1 { "" } else { "s" }, if n == 1 { "isn't" } else { "aren't" }))
    }

    /// ... and structured, for an agent. Without numbers if it couldn't be
    /// read: zeros would say it's empty.
    pub fn to_json(&self, path: &Path) -> serde_json::Value {
        if self.unknown() {
            return serde_json::json!({"path": path.display().to_string(), "could_read": false});
        }
        serde_json::json!({
            "path": path.display().to_string(),
            "could_read": true,
            "folders_not_read": if self.from_scan { 0 } else { self.unread },
            "kind": format!("{:?}", self.kind),
            "bytes": self.bytes,
            "files": self.files,
            "folders": self.dirs,
            "direct_items": self.items(),
            "newest_unix": self.newest,
            "partial": self.partial && !self.from_scan,
            "from_scan": self.from_scan,
            "git_branch": self.git,
            "types": self.top_by_size(12).iter().map(|t| serde_json::json!({"type": kind_label(t.kind), "files": t.files, "bytes": t.bytes})).collect::<Vec<_>>(),
            "extensions": self.exts.iter().map(|(e, f, b)| serde_json::json!({"ext": e, "files": f, "bytes": b})).collect::<Vec<_>>(),
            "biggest": self.biggest.iter().map(|(p, b, d)| serde_json::json!({"path": p.display().to_string(), "bytes": b, "folder": d})).collect::<Vec<_>>(),
            "activity_last_12_months": self.activity.to_vec(),
        })
    }
}

pub const UNKNOWN: &str = "trees couldn't look inside, so what's in it isn't known.";

pub fn kind_label(k: Kind) -> &'static str {
    match k {
        Kind::Folder => "Folders",
        Kind::Video => "Video",
        Kind::Image => "Images",
        Kind::Audio => "Audio",
        Kind::Document => "Docs",
        Kind::Code => "Code",
        Kind::Archive => "Archives",
        Kind::App => "Apps",
        Kind::Other => "Other",
    }
}

pub fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// "just now", "5 min ago", "3 days ago", "2 years ago".
pub fn ago(t: i64, now: i64) -> String {
    let d = (now - t).max(0);
    let plural = |n: i64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match d {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", d / 60),
        3600..86_400 => plural(d / 3600, "hour"),
        86_400..2_592_000 => plural(d / 86_400, "day"),
        2_592_000..31_536_000 => plural(d / 2_592_000, "month"),
        _ => plural(d / 31_536_000, "year"),
    }
}

/// Markers found directly inside a folder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Markers {
    pub git: bool,
    pub project: bool,
    pub downloads: bool,
}

/// Names that mark a code project.
const PROJECT_FILES: &[&str] = &["cargo.toml", "package.json", "pyproject.toml", "setup.py", "go.mod", "cmakelists.txt", "pom.xml", "build.gradle", "build.gradle.kts", "makefile", "gemfile", "composer.json", "deno.json"];

pub fn is_project_file(name_lower: &str) -> bool {
    PROJECT_FILES.contains(&name_lower) || name_lower.ends_with(".sln") || name_lower.ends_with(".csproj")
}

/// The folder's kind: markers win, then whichever type holds most of it.
pub fn classify(m: Markers, types: &[TypeShare]) -> FolderKind {
    if m.git {
        return FolderKind::Repo;
    }
    if m.downloads {
        return FolderKind::Downloads;
    }
    if m.project {
        return FolderKind::Code;
    }
    let files: u64 = types.iter().map(|t| t.files).sum();
    let bytes: u64 = types.iter().map(|t| t.bytes).sum();
    // A handful of files says little (one config.toml isn't a code project).
    if files < 5 {
        return FolderKind::Generic;
    }
    let share = |k: Kind, by_bytes: bool| {
        let t = types.iter().find(|t| t.kind == k);
        let v = t.map(|t| if by_bytes { t.bytes } else { t.files }).unwrap_or(0);
        v as f64 / (if by_bytes { bytes } else { files }).max(1) as f64
    };
    // Videos are judged by size (a few films and many .srt/.nfo files), the
    // rest by count.
    if share(Kind::Video, true) > 0.6 {
        FolderKind::Videos
    } else if share(Kind::Image, false) > 0.55 {
        FolderKind::Photos
    } else if share(Kind::Audio, false) > 0.5 {
        FolderKind::Music
    } else if share(Kind::Code, false) > 0.45 {
        FolderKind::Code
    } else if share(Kind::Document, false) > 0.5 {
        FolderKind::Docs
    } else {
        FolderKind::Generic
    }
}

/// The branch checked out in the repo at `dir` (reads `.git/HEAD`; a
/// worktree's `.git` file points at its real git dir).
pub fn git_branch(dir: &Path) -> Option<String> {
    // An online-only repo stays that way: no branch name rather than a download.
    let read = |p: &Path| if crate::cloud::online_only(p) { None } else { std::fs::read_to_string(p).ok() };
    let dotgit = dir.join(".git");
    // Nor is another computer contacted because a link or a file here names it.
    if crate::links::leaves(dir, &dotgit) {
        return None;
    }
    let gitdir = if dotgit.is_dir() {
        dotgit
    } else {
        let s = read(&dotgit)?;
        let p = PathBuf::from(s.trim().strip_prefix("gitdir:")?.trim());
        if p.is_absolute() { p } else { dir.join(p) }
    };
    if crate::links::leaves(dir, &gitdir) {
        return None;
    }
    let head = read(&gitdir.join("HEAD"))?;
    let head = head.trim();
    Some(match head.strip_prefix("ref:") {
        Some(r) => r.trim().trim_start_matches("refs/heads/").to_string(),
        None => head.chars().take(7).collect(),
    })
}

/// Months between two unix times, by calendar-ish 30.44-day months.
fn months_ago(t: i64, now: i64) -> i64 {
    (now - t).max(0) / 2_629_800
}

fn is_downloads(dir: &Path) -> bool {
    dirs::download_dir().is_some_and(|d| d == dir) || dir.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("downloads"))
}

/// Walk `dir` within the budget and sum it up. `cancel` stops it early
/// (returns None).
pub fn summarize(dir: &Path, cancel: &AtomicBool, max_entries: u64, max_ms: u64) -> Option<Summary> {
    let started = Instant::now();
    let now = now_secs();
    let mut s = Summary::default();
    let mut types: HashMap<Kind, (u64, u64)> = HashMap::new();
    let mut exts: HashMap<String, (u64, u64)> = HashMap::new();
    let mut markers = Markers { downloads: is_downloads(dir), ..Default::default() };
    // Direct children: (name, is_dir, bytes so far, path).
    let mut direct: Vec<(String, bool, u64, PathBuf)> = Vec::new();
    let mut deeper_media: Vec<PathBuf> = Vec::new();
    // (folder, index of the direct child it's under).
    let mut queue: VecDeque<(PathBuf, Option<usize>)> = VecDeque::new();
    queue.push_back((dir.to_path_buf(), None));
    let mut seen: u64 = 0;
    let mut first = true;
    while let Some((d, top)) = queue.pop_front() {
        let rd = match std::fs::read_dir(&d) {
            Ok(rd) => rd,
            Err(_) => {
                if first {
                    s.denied = true;
                    return Some(s);
                }
                s.unread += 1;
                continue;
            }
        };
        for e in rd.flatten() {
            seen += 1;
            if seen % 256 == 0 {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                if started.elapsed().as_millis() as u64 > max_ms {
                    s.partial = true;
                }
            }
            if seen > max_entries {
                s.partial = true;
            }
            if s.partial {
                break;
            }
            let Ok(ft) = e.file_type() else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path();
            // Links and junctions aren't followed (loops, other drives).
            if ft.is_symlink() {
                continue;
            }
            let md = e.metadata().ok();
            let mtime = md.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
            if ft.is_dir() {
                s.dirs += 1;
                let here = if first {
                    s.direct_dirs += 1;
                    if name.eq_ignore_ascii_case(".git") {
                        markers.git = true;
                    }
                    direct.push((name.clone(), true, 0, path.clone()));
                    Some(direct.len() - 1)
                } else {
                    top
                };
                // Version control internals are counted as one folder, not walked.
                if !name.eq_ignore_ascii_case(".git") {
                    queue.push_back((path, here));
                }
                continue;
            }
            let size = md.as_ref().map(|m| m.len()).unwrap_or(0);
            // Online-only pictures count, but aren't picked for the folder's face.
            let cloud = md.as_ref().is_some_and(crate::fileops::is_cloud_only);
            let ext = entries::ext_of(&name);
            let kind = entries::kind_at(&path, &name, &ext, false);
            s.files += 1;
            s.bytes += size;
            s.newest = s.newest.max(mtime);
            let t = types.entry(kind).or_default();
            t.0 += 1;
            t.1 += size;
            if !ext.is_empty() {
                let x = exts.entry(ext).or_default();
                x.0 += 1;
                x.1 += size;
            }
            if mtime > 0 {
                let m = months_ago(mtime, now);
                if m < 12 {
                    s.activity[11 - m as usize] += 1;
                }
            }
            if matches!(kind, Kind::Image | Kind::Video) {
                s.media_count += 1;
            }
            if first {
                s.direct_files += 1;
                if name.eq_ignore_ascii_case(".git") {
                    markers.git = true; // a worktree's .git file
                }
                if is_project_file(&name.to_lowercase()) {
                    markers.project = true;
                }
                if matches!(kind, Kind::Image | Kind::Video) && !cloud && s.media.len() < MEDIA_KEEP {
                    s.media.push(path.clone());
                }
                direct.push((name, false, size, path));
            } else {
                if let Some(i) = top {
                    direct[i].2 += size;
                }
                if matches!(kind, Kind::Image | Kind::Video) && !cloud && deeper_media.len() < MEDIA_KEEP {
                    deeper_media.push(path);
                }
            }
        }
        first = false;
        if s.partial {
            break;
        }
    }
    for p in deeper_media {
        if s.media.len() >= MEDIA_KEEP {
            break;
        }
        s.media.push(p);
    }
    // First few items, folders first then by natural name (like the listing).
    let mut names: Vec<(String, bool)> = direct.iter().map(|(n, d, _, _)| (n.clone(), *d)).collect();
    names.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| entries::natural_cmp(&a.0, &b.0)));
    names.truncate(FIRST_KEEP);
    s.first = names;
    let mut big: Vec<(PathBuf, u64, bool)> = direct.into_iter().map(|(_, d, b, p)| (p, b, d)).collect();
    big.sort_by(|a, b| b.1.cmp(&a.1));
    big.retain(|x| x.1 > 0);
    big.truncate(BIGGEST_KEEP);
    s.biggest = big;
    s.types = types.into_iter().map(|(kind, (files, bytes))| TypeShare { kind, files, bytes }).collect();
    s.types.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(b.files.cmp(&a.files)));
    let mut ex: Vec<(String, u64, u64)> = exts.into_iter().map(|(e, (f, b))| (e, f, b)).collect();
    ex.sort_by(|a, b| b.2.cmp(&a.2).then(b.1.cmp(&a.1)));
    ex.truncate(6);
    s.exts = ex;
    s.kind = classify(markers, &s.types);
    if markers.git {
        s.git = git_branch(dir);
    }
    Some(s)
}

/// Exact totals from a saved space scan of this folder.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanFacts {
    pub bytes: u64,
    pub files: u64,
    pub newest: i64,
    /// Biggest children (path, bytes, is folder), from the scan tree.
    pub biggest: Vec<(PathBuf, u64, bool)>,
}

impl ScanFacts {
    pub fn from_node(dir: &Path, n: &crate::space::scan::Node) -> ScanFacts {
        let biggest = n.children.iter().filter(|c| !c.aggregate && !c.unseen).take(BIGGEST_KEEP).map(|c| (dir.join(&c.name), c.size, c.is_dir)).collect();
        ScanFacts { bytes: n.size, files: n.files, newest: n.newest, biggest }
    }
}

/// Put a scan's exact totals into a walked summary.
pub fn merge_scan(s: &mut Summary, f: &ScanFacts) {
    s.bytes = f.bytes;
    s.files = f.files.max(s.files);
    s.newest = s.newest.max(f.newest);
    if !f.biggest.is_empty() {
        s.biggest = f.biggest.clone();
    }
    s.from_scan = true;
}

// ------------------------------------------------------------ cache and workers

struct Job {
    path: PathBuf,
    mtime: Option<SystemTime>,
    cancel: Arc<AtomicBool>,
}

struct Queue {
    jobs: Mutex<Vec<Job>>,
    cv: Condvar,
}

struct Slot {
    /// The folder's modified time the summary was made for...
    mtime: Option<SystemTime>,
    /// ...and the one the pending walk is for.
    want: Option<SystemTime>,
    summary: Option<Arc<Summary>>,
    /// In the queue or being walked: its cancel flag.
    pending: Option<Arc<AtomicBool>>,
    last_wanted: u64,
}

type Done = (PathBuf, Option<SystemTime>, Summary);

pub struct FolderInfo {
    slots: HashMap<PathBuf, Slot>,
    queue: Arc<Queue>,
    tx: Sender<Done>,
    rx: Receiver<Done>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    started: bool,
    frame: u64,
    pub budget: (u64, u64),
    /// Summaries that arrived so far (a change counter for re-sorting).
    pub arrivals: u64,
}

impl FolderInfo {
    pub fn new(repaint: Arc<dyn Fn() + Send + Sync>) -> FolderInfo {
        let (tx, rx) = channel();
        FolderInfo { slots: HashMap::new(), queue: Arc::new(Queue { jobs: Mutex::new(Vec::new()), cv: Condvar::new() }), tx, rx, repaint, started: false, frame: 1, budget: (MAX_ENTRIES, MAX_TIME_MS), arrivals: 0 }
    }

    fn start_workers(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        for i in 0..WORKERS {
            let q = self.queue.clone();
            let tx = self.tx.clone();
            let repaint = self.repaint.clone();
            let (max_e, max_ms) = self.budget;
            let _ = std::thread::Builder::new().name(format!("trees-folderinfo-{i}")).spawn(move || loop {
                let job = {
                    let mut jobs = q.jobs.lock().unwrap();
                    loop {
                        // Newest first: what's on screen now.
                        if let Some(j) = jobs.pop() {
                            break j;
                        }
                        jobs = q.cv.wait(jobs).unwrap();
                    }
                };
                if job.cancel.load(Ordering::Relaxed) {
                    continue;
                }
                if let Some(s) = summarize(&job.path, &job.cancel, max_e, max_ms) {
                    if !job.cancel.load(Ordering::Relaxed) {
                        if tx.send((job.path, job.mtime, s)).is_err() {
                            return;
                        }
                        repaint();
                    }
                }
            });
        }
    }

    /// The summary for `dir` (whose modified time is `mtime`), if known. A
    /// changed modified time queues a fresh walk and keeps showing the old
    /// summary meanwhile. Call every frame the folder is on screen: anything
    /// not asked for in a frame is cancelled at `end_frame`.
    pub fn get(&mut self, dir: &Path, mtime: Option<SystemTime>) -> Option<Arc<Summary>> {
        let frame = self.frame;
        // Called for every folder row every frame: only allocate the key
        // the first time a folder is seen.
        if !self.slots.contains_key(dir) {
            self.slots.insert(dir.to_path_buf(), Slot { mtime, want: mtime, summary: None, pending: None, last_wanted: frame });
        }
        let slot = self.slots.get_mut(dir).expect("just inserted");
        slot.last_wanted = frame;
        let fresh = slot.summary.is_some() && slot.mtime == mtime;
        let out = slot.summary.clone();
        if !fresh && slot.pending.is_none() {
            let cancel = Arc::new(AtomicBool::new(false));
            slot.pending = Some(cancel.clone());
            slot.want = mtime;
            self.queue.jobs.lock().unwrap().push(Job { path: dir.to_path_buf(), mtime, cancel });
            self.queue.cv.notify_one();
            self.start_workers();
        }
        out
    }

    /// Known summary without asking for one.
    pub fn peek(&self, dir: &Path) -> Option<Arc<Summary>> {
        self.slots.get(dir).and_then(|s| s.summary.clone())
    }

    /// Being worked out right now (or queued).
    pub fn is_pending(&self, dir: &Path) -> bool {
        self.slots.get(dir).is_some_and(|s| s.pending.is_some())
    }

    /// Number of known summaries (changes when new ones arrive).
    pub fn known(&self) -> usize {
        self.slots.values().filter(|s| s.summary.is_some()).count()
    }

    /// Take finished walks. `scan` gives exact totals for folders a saved
    /// space scan covers.
    pub fn poll(&mut self, scan: impl Fn(&Path) -> Option<ScanFacts>) -> bool {
        let mut got = false;
        while let Ok((p, mtime, mut s)) = self.rx.try_recv() {
            let Some(slot) = self.slots.get_mut(&p) else { continue };
            if slot.want != mtime {
                continue; // a newer walk is on its way
            }
            slot.mtime = mtime;
            if let Some(f) = scan(&p) {
                merge_scan(&mut s, &f);
            }
            slot.summary = Some(Arc::new(s));
            slot.pending = None;
            self.arrivals += 1;
            got = true;
        }
        got
    }

    /// Cancel walks for folders nobody asked about this frame, and keep the
    /// cache small. Call once per frame, after drawing.
    pub fn end_frame(&mut self) {
        let frame = self.frame;
        let mut dropped = false;
        for slot in self.slots.values_mut() {
            if slot.last_wanted < frame {
                if let Some(c) = slot.pending.take() {
                    c.store(true, Ordering::Relaxed);
                    dropped = true;
                }
            }
        }
        if dropped {
            self.queue.jobs.lock().unwrap().retain(|j| !j.cancel.load(Ordering::Relaxed));
        }
        if self.slots.len() > MAX_CACHED {
            let mut ages: Vec<(u64, PathBuf)> = self.slots.iter().filter(|(_, s)| s.pending.is_none()).map(|(p, s)| (s.last_wanted, p.clone())).collect();
            ages.sort();
            let extra = self.slots.len() - MAX_CACHED * 3 / 4;
            for (_, p) in ages.into_iter().take(extra) {
                self.slots.remove(&p);
            }
        }
        self.frame += 1;
    }

    /// Forget everything about `dir` (it changed in a way its modified time
    /// doesn't show, like a refresh asked for by the user).
    pub fn forget(&mut self, dir: &Path) {
        if let Some(s) = self.slots.remove(dir) {
            if let Some(c) = s.pending {
                c.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Jobs waiting (not yet picked up by a worker).
    pub fn queued(&self) -> usize {
        self.queue.jobs.lock().unwrap().len()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::fs;

    pub fn temp_tree(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("trees-folderinfo-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("sub/deeper")).unwrap();
        fs::write(d.join("a.jpg"), vec![0u8; 1000]).unwrap();
        fs::write(d.join("b.png"), vec![0u8; 500]).unwrap();
        fs::write(d.join("notes.txt"), b"hi").unwrap();
        fs::write(d.join("sub/clip.mp4"), vec![0u8; 5000]).unwrap();
        fs::write(d.join("sub/deeper/c.jpg"), vec![0u8; 100]).unwrap();
        d
    }

    #[cfg(windows)]
    #[test]
    fn online_only_files_stay_closed() {
        let d = temp_tree("cloud");
        fs::create_dir_all(d.join(".git")).unwrap();
        fs::write(d.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        crate::cloud::mark_for_test(&d.join("a.jpg"), true);
        crate::cloud::mark_for_test(&d.join("sub/clip.mp4"), true);
        crate::cloud::mark_for_test(&d.join(".git/HEAD"), true);
        let s = summarize(&d, &AtomicBool::new(false), 10_000, 10_000).unwrap();
        assert_eq!(s.media_count, 4, "still counted");
        assert_eq!(s.media, [d.join("b.png"), d.join("sub/deeper/c.jpg")]);
        assert_eq!(s.git, None);
        crate::cloud::mark_for_test(&d.join(".git/HEAD"), false);
        assert_eq!(git_branch(&d).as_deref(), Some("main"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn summarize_counts_everything_below() {
        let d = temp_tree("count");
        let s = summarize(&d, &AtomicBool::new(false), 10_000, 10_000).unwrap();
        assert_eq!(s.files, 5);
        assert_eq!(s.dirs, 2);
        assert_eq!(s.bytes, 1000 + 500 + 2 + 5000 + 100);
        assert_eq!((s.direct_files, s.direct_dirs), (3, 1));
        assert!(!s.partial);
        assert_eq!(s.media_count, 4);
        // Direct media first, then deeper.
        assert_eq!(s.media.len(), 4);
        assert!(s.media[0].parent() == Some(d.as_path()));
        // Folders first in the peek list.
        assert_eq!(s.first[0], ("sub".to_string(), true));
        // The biggest direct item is the subfolder (5100 bytes below it).
        assert_eq!(s.biggest[0].1, 5100);
        assert!(s.biggest[0].2);
        let img = s.types.iter().find(|t| t.kind == Kind::Image).unwrap();
        assert_eq!((img.files, img.bytes), (3, 1600));
        assert_eq!(s.top_by_size(1)[0].kind, Kind::Video);
        assert_eq!(s.top_by_count(1)[0].kind, Kind::Image);
        assert!(s.newest > 0);
        assert_eq!(s.activity[11], 5, "all files are from this month");
        fs::remove_dir_all(&d).unwrap();
    }

    /// A folder further in that Windows keeps us out of.
    #[cfg(windows)]
    #[test]
    fn a_folder_further_in_that_cant_be_read_is_counted() {
        let d = std::env::temp_dir().join(format!("trees-unread-{}", std::process::id()));
        let shut = d.join("a").join("shut");
        std::fs::create_dir_all(&shut).unwrap();
        std::fs::write(d.join("a").join("x.txt"), "12345").unwrap();
        // Everyone may not list it, then everyone may again.
        let icacls = |args: &[&str]| assert!(std::process::Command::new("icacls").arg(&shut).args(args).output().unwrap().status.success());
        icacls(&["/deny", "*S-1-1-0:(RD)"]);
        let s = summarize(&d, &AtomicBool::new(false), 1000, 10_000);
        icacls(&["/remove:d", "*S-1-1-0"]);
        std::fs::remove_dir_all(&d).unwrap();
        let s = s.unwrap();
        assert_eq!((s.unread, s.denied, s.bytes, s.dirs), (1, false, 5, 2));
        assert_eq!(s.unread_label().unwrap(), "1 folder in it couldn't be read, and isn't counted");
        assert!(s.to_text(&d).contains("couldn't be read"));
        assert_eq!(s.to_json(&d)["folders_not_read"], 1);
        assert!(Summary { unread: 1, from_scan: true, ..s }.unread_label().is_none());
    }

    #[test]
    fn summarize_stops_at_budget_and_cancel() {
        let d = temp_tree("budget");
        let s = summarize(&d, &AtomicBool::new(false), 2, 10_000).unwrap();
        assert!(s.partial);
        assert!(s.files + s.dirs <= 2);
        assert!(summarize(&d, &AtomicBool::new(true), 10_000, 10_000).is_some(), "small folders finish before the first cancel check");
        let mut no = summarize(&d.join("missing"), &AtomicBool::new(false), 10, 10).unwrap();
        assert!(no.denied);
        assert_eq!(no.to_json(Path::new("/x")), serde_json::json!({"path": "/x", "could_read": false}));
        assert!(no.to_text(Path::new("/x")).ends_with("isn't known.\n"));
        // A space scan could read it: its numbers count.
        merge_scan(&mut no, &ScanFacts { bytes: 7, ..Default::default() });
        assert_eq!((&no.to_json(Path::new("/x"))["bytes"], &no.to_json(Path::new("/x"))["could_read"]), (&7.into(), &true.into()));
        fs::remove_dir_all(&d).unwrap();
    }

    /// Not there even if it would answer: reading it would sign in there.
    #[cfg(windows)]
    #[test]
    fn a_branch_isnt_looked_up_on_another_computer() {
        let d = std::env::temp_dir().join(format!("trees-gitaway-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("real")).unwrap();
        fs::create_dir_all(d.join("repo")).unwrap();
        fs::write(d.join("real/HEAD"), "ref: refs/heads/main").unwrap();
        // This form opens, but can't be told from one on another computer.
        let unsure = format!(r"\\?\GLOBALROOT\??\{}", d.join("real").display());
        assert!(fs::read(format!(r"{unsure}\HEAD")).is_ok());
        for (to, branch) in [("../real".to_string(), Some("main")), (d.join("real").display().to_string(), Some("main")), (unsure.clone(), None)] {
            fs::write(d.join("repo/.git"), format!("gitdir: {to}\n")).unwrap();
            assert_eq!(git_branch(&d.join("repo")).as_deref(), branch, "{to}");
        }
        fs::remove_file(d.join("repo/.git")).unwrap();
        let linked = std::os::windows::fs::symlink_dir(&unsure, d.join("repo/.git"));
        assert!(linked.is_ok() || std::env::var_os("CI").is_none(), "{linked:?}");
        if linked.is_ok() {
            assert_eq!(git_branch(&d.join("repo")), None);
            // Nobody is there (an address kept for examples, used nowhere else
            // here): asking whether it's a folder takes 20 s.
            fs::remove_dir(d.join("repo/.git")).unwrap();
            std::os::windows::fs::symlink_dir(r"\\192.0.2.2\share", d.join("repo/.git")).unwrap();
            let t = Instant::now();
            assert_eq!(git_branch(&d.join("repo")), None);
            assert!(t.elapsed().as_secs() < 10, "{:?}", t.elapsed());
        }
        // On one computer, its own folders are fine and another's aren't.
        let (a, b) = (Path::new(r"\\a\s\repo"), Path::new(r"\\b\s\x"));
        assert!(!crate::links::leaves(a, Path::new(r"\\A\S\x")) && crate::links::leaves(a, b) && crate::links::leaves(&d, b));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn git_repos_are_found_and_not_walked() {
        let d = temp_tree("git");
        fs::create_dir_all(d.join(".git/objects")).unwrap();
        fs::write(d.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        fs::write(d.join(".git/objects/blob"), vec![0u8; 9999]).unwrap();
        let s = summarize(&d, &AtomicBool::new(false), 10_000, 10_000).unwrap();
        assert_eq!(s.kind, FolderKind::Repo);
        assert_eq!(s.git.as_deref(), Some("feature/x"));
        assert_eq!(s.files, 5, ".git contents aren't counted");
        fs::write(d.join(".git/HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(git_branch(&d).as_deref(), Some("0123456"));
        fs::remove_dir_all(&d).unwrap();
    }

    fn ts(kind: Kind, files: u64, bytes: u64) -> TypeShare {
        TypeShare { kind, files, bytes }
    }

    #[test]
    fn classify_by_markers_then_mix() {
        let none = Markers::default();
        assert_eq!(classify(Markers { git: true, project: true, downloads: true }, &[]), FolderKind::Repo);
        assert_eq!(classify(Markers { downloads: true, ..none }, &[ts(Kind::Video, 9, 9)]), FolderKind::Downloads);
        assert_eq!(classify(Markers { project: true, ..none }, &[]), FolderKind::Code);
        // Two films and a pile of subtitles: videos, by size.
        assert_eq!(classify(none, &[ts(Kind::Video, 2, 8_000_000_000), ts(Kind::Other, 40, 400_000)]), FolderKind::Videos);
        assert_eq!(classify(none, &[ts(Kind::Image, 80, 100), ts(Kind::Video, 2, 50)]), FolderKind::Photos);
        assert_eq!(classify(none, &[ts(Kind::Audio, 12, 100), ts(Kind::Image, 1, 1)]), FolderKind::Music);
        assert_eq!(classify(none, &[ts(Kind::Code, 50, 100), ts(Kind::Other, 40, 100)]), FolderKind::Code);
        assert_eq!(classify(none, &[ts(Kind::Document, 6, 100), ts(Kind::Other, 4, 100)]), FolderKind::Docs);
        assert_eq!(classify(none, &[ts(Kind::Audio, 5, 100)]), FolderKind::Music);
        assert_eq!(classify(none, &[ts(Kind::Other, 6, 100), ts(Kind::Image, 4, 100)]), FolderKind::Generic);
        assert_eq!(classify(none, &[]), FolderKind::Generic);
        assert_eq!(classify(none, &[ts(Kind::Code, 1, 100)]), FolderKind::Generic, "one file isn't a mix");
    }

    #[test]
    fn scan_totals_replace_the_walk() {
        let mut s = Summary { bytes: 10, files: 3, partial: true, ..Default::default() };
        merge_scan(&mut s, &ScanFacts { bytes: 999, files: 50, newest: 7, biggest: vec![(PathBuf::from("/x/big"), 900, true)] });
        assert_eq!((s.bytes, s.files, s.newest), (999, 50, 7));
        assert!(s.from_scan);
        assert_eq!(s.size_label(), entries::human_size(999), "no + once the scan vouches for it");
        let n = crate::space::scan::Node { name: "r".into(), size: 5, files: 2, is_dir: true, newest: 3, children: vec![crate::space::scan::Node { name: "f".into(), size: 5, files: 1, ..Default::default() }], ..Default::default() };
        let f = ScanFacts::from_node(Path::new("/r"), &n);
        assert_eq!(f.biggest, vec![(PathBuf::from("/r").join("f"), 5, false)]);
    }

    #[test]
    fn labels_read_well() {
        assert_eq!(group(1234567), "1,234,567");
        assert_eq!(ago(100, 100), "just now");
        assert_eq!(ago(0, 3 * 86_400), "3 days ago");
        assert_eq!(ago(0, 3600), "1 hour ago");
        let s = Summary { files: 30_000, partial: true, ..Default::default() };
        assert_eq!(s.files_label(), "30,000 files+");
        let j = s.to_json(Path::new("/x"));
        assert_eq!(j["files"], 30_000);
        assert_eq!(j["partial"], true);
    }

    fn wait_for(fi: &mut FolderInfo, d: &Path, mtime: Option<SystemTime>) -> Option<Arc<Summary>> {
        for _ in 0..400 {
            fi.poll(|_| None);
            if let Some(s) = fi.get(d, mtime) {
                if !fi.is_pending(d) {
                    return Some(s);
                }
            }
            fi.end_frame();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        None
    }

    #[test]
    fn cache_walks_once_and_again_when_mtime_changes() {
        let d = temp_tree("cache");
        let mut fi = FolderInfo::new(Arc::new(|| {}));
        let t1 = Some(UNIX_EPOCH + std::time::Duration::from_secs(1));
        let s = wait_for(&mut fi, &d, t1).expect("summary arrives");
        assert_eq!(s.files, 5);
        // Same mtime: cached, nothing queued.
        assert!(fi.get(&d, t1).is_some());
        assert!(!fi.is_pending(&d));
        // A new mtime: the old summary still shows while it's walked again.
        fs::write(d.join("new.txt"), b"x").unwrap();
        let t2 = Some(UNIX_EPOCH + std::time::Duration::from_secs(2));
        assert_eq!(fi.get(&d, t2).unwrap().files, 5);
        assert!(fi.is_pending(&d));
        let mut s2 = None;
        for _ in 0..400 {
            fi.poll(|_| None);
            if let Some(s) = fi.get(&d, t2).filter(|_| !fi.is_pending(&d)) {
                s2 = Some(s);
                break;
            }
            fi.end_frame();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(s2.unwrap().files, 6);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn unwanted_folders_are_cancelled() {
        let mut fi = FolderInfo::new(Arc::new(|| {}));
        // Don't start workers: queue directly through get, then skip a frame.
        fi.started = true;
        fi.get(Path::new("/nowhere/a"), None);
        fi.get(Path::new("/nowhere/b"), None);
        assert_eq!(fi.queued(), 2);
        fi.end_frame();
        // Only b is still on screen.
        fi.get(Path::new("/nowhere/b"), None);
        fi.end_frame();
        assert_eq!(fi.queued(), 1);
        assert!(!fi.is_pending(Path::new("/nowhere/a")));
        assert!(fi.is_pending(Path::new("/nowhere/b")));
        // Asked for again later: queued again.
        fi.get(Path::new("/nowhere/a"), None);
        assert!(fi.is_pending(Path::new("/nowhere/a")));
    }

    #[test]
    fn a_cancelled_refresh_is_asked_for_again() {
        let mut fi = FolderInfo::new(Arc::new(|| {}));
        fi.started = true; // no workers: drive it by hand
        let p = Path::new("/nowhere/c");
        let t1 = Some(UNIX_EPOCH);
        fi.get(p, t1);
        // Pretend the first walk finished.
        fi.tx.send((p.to_path_buf(), t1, Summary { files: 1, ..Default::default() })).unwrap();
        fi.poll(|_| None);
        let t2 = Some(UNIX_EPOCH + std::time::Duration::from_secs(5));
        assert_eq!(fi.get(p, t2).unwrap().files, 1);
        fi.end_frame();
        fi.end_frame(); // scrolled away: the refresh is cancelled
        assert!(!fi.is_pending(p));
        fi.get(p, t2);
        assert!(fi.is_pending(p), "still stale, so it's walked again");
    }

    #[test]
    fn scan_facts_merge_on_arrival() {
        let d = temp_tree("scanmerge");
        let mut fi = FolderInfo::new(Arc::new(|| {}));
        let dd = d.clone();
        let mut got = None;
        for _ in 0..400 {
            fi.poll(|p| (p == dd).then(|| ScanFacts { bytes: 42, files: 9, newest: 0, biggest: vec![] }));
            if let Some(s) = fi.get(&d, None).filter(|_| !fi.is_pending(&d)) {
                got = Some(s);
                break;
            }
            fi.end_frame();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let s = got.unwrap();
        assert_eq!((s.bytes, s.files), (42, 9));
        assert!(s.from_scan);
        fs::remove_dir_all(&d).unwrap();
    }
}
