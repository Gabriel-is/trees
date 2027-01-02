//! The disk scan: walks a folder or drive in parallel, builds a size tree
//! for the map, and gathers the Glass-style analysis (categories, when space
//! was added, duplicates, junk, old downloads) in the same pass.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

use super::categories as cat;
use crate::entries::Kind;
use crate::tsniff;

/// Files kept individually per folder in the tree; the rest of that folder's
/// files become one "N smaller files" entry, so a drive with millions of
/// files still fits comfortably in memory.
const FILES_PER_DIR: usize = 48;
/// Same name and size, at least this big: listed as a likely duplicate.
const DUPE_MIN: u64 = 50 * 1024 * 1024;
/// Videos at least this big that aren't HEVC/AV1 by name: re-encode candidates.
const REENCODE_MIN: u64 = 700 * 1024 * 1024;
/// Rough share a re-encode to HEVC gives back.
pub const REENCODE_SAVE: f64 = 0.45;
const LARGEST_KEEP: usize = 200;
/// Files at least this big are checked one by one on a quick rescan: a file
/// growing in place doesn't touch its folder's modified time, and big files
/// are where the space is.
const BIG: u64 = 16 * 1024 * 1024;
/// A quick rescan still walks everything when the last full walk is older.
pub const FULL_EVERY: i64 = 7 * 86_400;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Node {
    pub name: String,
    pub size: u64,
    /// Files under this node (1 for a file).
    pub files: u64,
    pub is_dir: bool,
    /// The "N smaller files" stand-in for a folder's small files.
    pub aggregate: bool,
    /// The part of a drive the scan couldn't see (system files, no access).
    pub unseen: bool,
    /// Couldn't be read (access denied).
    pub denied: bool,
    /// A `.ts` / `.mts` that's TypeScript, not video.
    pub ts_code: bool,
    /// Newest modification time below this node (unix seconds).
    pub newest: i64,
    /// Sorted biggest first.
    pub children: Vec<Node>,
}

impl Node {
    /// Find a node by the names along the way from this one.
    pub fn at(&self, names: &[String]) -> Option<&Node> {
        let mut n = self;
        for name in names {
            n = n.children.iter().find(|c| &c.name == name)?;
        }
        Some(n)
    }

    /// Take a node out of the tree (after it was recycled), fixing sizes up
    /// the chain. Returns its size.
    pub fn remove(&mut self, names: &[String]) -> Option<u64> {
        let (last, path) = names.split_last()?;
        let mut chain: Vec<*mut Node> = vec![self as *mut Node];
        let mut n: &mut Node = self;
        for name in path {
            n = n.children.iter_mut().find(|c| &c.name == name)?;
            chain.push(n as *mut Node);
        }
        let i = n.children.iter().position(|c| &c.name == last)?;
        let gone = n.children.remove(i);
        for p in chain {
            // SAFETY: each pointer is a distinct ancestor; no other borrows are live.
            let p = unsafe { &mut *p };
            p.size = p.size.saturating_sub(gone.size);
            p.files = p.files.saturating_sub(gone.files);
        }
        Some(gone.size)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Junk {
    pub path: PathBuf,
    /// "build", "marked", "cache"
    pub kind: Cow<'static, str>,
    pub reason: Cow<'static, str>,
    pub bytes: u64,
    pub files: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Dupe {
    pub name: String,
    pub size: u64,
    pub paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Analysis {
    /// category id -> (bytes, files)
    pub cats: HashMap<String, (u64, u64)>,
    /// "YYYY-MM" -> category id -> bytes (by file date)
    pub months: HashMap<String, HashMap<String, u64>>,
    /// Biggest files: (bytes, path, category)
    pub largest: Vec<(u64, PathBuf, String)>,
    pub dupes: Vec<Dupe>,
    pub junk: Vec<Junk>,
    /// Re-encode candidates: (files, bytes), plus the folders holding most.
    pub reencode: (u64, u64),
    pub reencode_dirs: Vec<(PathBuf, u64, u64)>,
    /// Installers/archives in Downloads older than 30 days: (files, bytes) + biggest.
    pub downloads_old: (u64, u64),
    pub downloads_top: Vec<(u64, PathBuf)>,
    /// Extension -> (bytes, files), biggest first.
    pub exts: Vec<(String, u64, u64)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScanResult {
    pub root: PathBuf,
    pub tree: Node,
    pub analysis: Analysis,
    pub started: i64,
    pub seconds: f64,
    /// (capacity, free) of the volume holding the root.
    pub volume: Option<(u64, u64)>,
    /// When every folder was last read from disk (unix seconds).
    pub full: i64,
    /// Folders read from disk this time, and folders reused unchanged.
    pub read: u64,
    pub reused: u64,
    /// Files that may take less than they count for: they're marked so, but
    /// Windows didn't say how much, or whether they have another name.
    pub unsure: u64,
    /// Files with more than one name (hard links) weren't looked for, so they
    /// count under each.
    pub names_unasked: bool,
    /// What each folder held, so the next scan can skip unchanged ones.
    pub index: HashMap<PathBuf, DirRec>,
}

/// One folder's own files, summed up: enough to rebuild its share of the
/// tree and the analysis without reading it again. Its tree nodes (files,
/// subfolders) come from the previous scan's tree.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DirRec {
    /// The folder's modified time (ns): changes when an entry is added,
    /// removed or renamed directly inside it.
    mtime: i64,
    /// The junk category and repo state it was read under.
    forced: Option<String>,
    in_repo: bool,
    /// Read as part of a JS/TS project above; and whether it holds a project file itself.
    in_project: bool,
    has_marker: bool,
    has_cargo: bool,
    file_bytes: u64,
    file_count: u64,
    newest: i64,
    forced_bytes: (u64, u64),
    cats: Vec<(String, u64, u64)>,
    months: Vec<(String, String, u64)>,
    exts: Vec<(String, u64, u64)>,
    /// Files of BIG size or more, plus the five biggest: (name, size, mtime s, category).
    big: Vec<(String, u64, i64, String)>,
    /// Archives in a Downloads folder: (size, name, newest of modified/created).
    dl: Vec<(u64, String, i64)>,
    /// What the files counted here are on their disk.
    ids: Vec<u128>,
}

pub struct ScanJob {
    pub root: PathBuf,
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    pub dirs: AtomicU64,
    pub current: Mutex<String>,
    pub cancel: AtomicBool,
    pub done: AtomicBool,
    pub result: Mutex<Option<Arc<ScanResult>>>,
    pub started: std::time::Instant,
    /// Folders reused from the previous scan.
    pub reused: AtomicU64,
    /// The scan to update; None reads everything.
    prev: std::sync::OnceLock<ScanResult>,
    /// (capacity, free) of a whole drive being scanned, for the progress bar.
    pub volume: std::sync::OnceLock<Option<(u64, u64)>>,
}

#[derive(Default)]
struct Acc {
    cats: HashMap<String, (u64, u64)>,
    months: HashMap<String, HashMap<String, u64>>,
    largest: BinaryHeap<Reverse<(u64, PathBuf, String)>>,
    dupes: HashMap<(u64, String), Vec<PathBuf>>,
    junk: Vec<Junk>,
    reencode: (u64, u64),
    reencode_dirs: HashMap<PathBuf, (u64, u64)>,
    downloads_old: (u64, u64),
    downloads_top: BinaryHeap<Reverse<(u64, PathBuf)>>,
    exts: HashMap<String, (u64, u64)>,
}

fn push_top<T: Ord>(heap: &mut BinaryHeap<Reverse<T>>, item: T, cap: usize) {
    if heap.len() >= cap {
        if let Some(Reverse(min)) = heap.peek() {
            if &item <= min {
                return;
            }
        }
    }
    heap.push(Reverse(item));
    if heap.len() > cap {
        heap.pop();
    }
}

impl Acc {
    fn merge(&mut self, o: Acc) {
        for (k, (b, n)) in o.cats {
            let e = self.cats.entry(k).or_default();
            e.0 += b;
            e.1 += n;
        }
        for (m, cats) in o.months {
            let e = self.months.entry(m).or_default();
            for (c, b) in cats {
                *e.entry(c).or_default() += b;
            }
        }
        for Reverse(x) in o.largest {
            push_top(&mut self.largest, x, LARGEST_KEEP);
        }
        for (k, v) in o.dupes {
            self.dupes.entry(k).or_default().extend(v);
        }
        self.junk.extend(o.junk);
        self.reencode.0 += o.reencode.0;
        self.reencode.1 += o.reencode.1;
        for (k, (n, b)) in o.reencode_dirs {
            let e = self.reencode_dirs.entry(k).or_default();
            e.0 += n;
            e.1 += b;
        }
        self.downloads_old.0 += o.downloads_old.0;
        self.downloads_old.1 += o.downloads_old.1;
        for Reverse(x) in o.downloads_top {
            push_top(&mut self.downloads_top, x, 20);
        }
        for (k, (b, n)) in o.exts {
            let e = self.exts.entry(k).or_default();
            e.0 += b;
            e.1 += n;
        }
    }
}

struct Ctx<'a> {
    job: &'a ScanJob,
    acc: Mutex<Acc>,
    now: i64,
    /// The files counted so far: one with more names (hard links) counts once.
    /// Windows' numbers are told apart only within one drive. That's enough as
    /// long as a scan stays on one: links, junctions and drives mounted in a
    /// folder are never followed.
    counted: Mutex<HashSet<u128>>,
    /// Whether to look for them.
    names: Names,
    prev: Option<&'a HashMap<PathBuf, DirRec>>,
    index: Mutex<HashMap<PathBuf, DirRec>>,
    unsure: AtomicU64,
    #[cfg(unix)]
    root_dev: u64,
}

/// Which junk folder a directory is, if any, and its category.
fn junk_kind(path_l: &str, name_l: &str, has_cargo: bool) -> Option<(&'static str, &'static str, &'static str)> {
    cat::marked_junk_dir(name_l)
        .map(|r| ("marked", r, "junk"))
        .or_else(|| {
            cat::build_junk_dir(name_l)
                .or_else(|| (name_l == "target" && has_cargo).then_some("Rust build output (cargo clean)"))
                .map(|r| ("build", r, "buildjunk"))
        })
        .or_else(|| cat::cache_dir(path_l, name_l).map(|r| ("cache", r, "apps")))
}

fn secs(t: std::io::Result<SystemTime>) -> Option<i64> {
    t.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64)
}

/// Bytes a file really takes on disk. Unix: allocated blocks. Windows: its
/// length, or less for a file that's sparse or compressed. None: it is, but
/// Windows didn't say.
#[cfg(unix)]
fn raw_bytes(_path: &Path, md: &fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(md.blocks() * 512)
}
/// A download that has reserved its room but not filled it says its full
/// length and takes almost nothing. Windows is asked only about files marked
/// so: it opens the file for the answer.
#[cfg(windows)]
fn raw_bytes(path: &Path, md: &fs::Metadata) -> Option<u64> {
    if !holds_less(md) {
        return Some(md.len());
    }
    #[cfg(test)]
    if path.ends_with("wont-say.mkv") {
        return None;
    }
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{GetLastError, SetLastError, NO_ERROR};
    use windows::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};
    // Long paths need the prefix; it takes only whole, plain ones.
    let asked = HSTRING::from(long_form(&std::path::absolute(path).ok()?).as_os_str());
    let mut high = 0u32;
    let low = unsafe {
        SetLastError(NO_ERROR);
        GetCompressedFileSizeW(&asked, Some(&mut high))
    };
    if low == INVALID_FILE_SIZE && unsafe { GetLastError() } != NO_ERROR {
        return None;
    }
    Some((high as u64) << 32 | low as u64)
}
#[cfg(not(any(unix, windows)))]
fn raw_bytes(_path: &Path, md: &fs::Metadata) -> Option<u64> {
    Some(md.len())
}

/// What each file in a folder is on its disk. A file with more names (hard
/// links) is the same under each. One question for the whole folder, and no
/// file is opened. None: Windows didn't say.
#[cfg(windows)]
fn ids_in(dir: &Path) -> Option<HashMap<std::ffi::OsString, u128>> {
    use std::os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle};
    use windows::Win32::Foundation::{ERROR_NO_MORE_FILES, HANDLE};
    use windows::Win32::Storage::FileSystem::{FileIdExtdDirectoryInfo, GetFileInformationByHandleEx, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_EXTD_DIR_INFO, FILE_LIST_DIRECTORY};
    const NAME: usize = std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
    #[cfg(test)]
    if dir.ends_with("wont-say") {
        return None;
    }
    let f = fs::OpenOptions::new().access_mode(FILE_LIST_DIRECTORY.0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0).open(dir).ok()?;
    let mut out = HashMap::new();
    // u64s, so that the entries are aligned.
    let mut buf = vec![0u64; 8 << 10];
    loop {
        // SAFETY: the buffer is as long as said and outlives the call.
        if let Err(e) = unsafe { GetFileInformationByHandleEx(HANDLE(f.as_raw_handle()), FileIdExtdDirectoryInfo, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32) } {
            return (e.code() == ERROR_NO_MORE_FILES.to_hresult()).then_some(out);
        }
        let mut at = 0;
        loop {
            // SAFETY: Windows fills the buffer with whole entries, each
            // `NextEntryOffset` after the one before; the name lies within.
            let (e, name) = unsafe {
                let p = buf.as_ptr().cast::<u8>().add(at);
                let e = &*p.cast::<FILE_ID_EXTD_DIR_INFO>();
                (e, std::slice::from_raw_parts(p.add(NAME).cast::<u16>(), e.FileNameLength as usize / 2))
            };
            out.insert(std::ffi::OsString::from_wide(name), u128::from_le_bytes(e.FileId.Identifier));
            if e.NextEntryOffset == 0 {
                break;
            }
            at += e.NextEntryOffset as usize;
        }
    }
}

/// Whether files with more than one name are looked for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Names {
    Asked,
    /// The disk can't have any.
    None,
    /// Not over the network: what a server says a file is can't be relied on.
    NotAsked,
}

fn names_on(root: &Path) -> Names {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        use windows::core::HSTRING;
        use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
        let Ok(whole) = std::path::absolute(root) else { return Names::NotAsked };
        let Some(Component::Prefix(p)) = whole.components().next() else { return Names::NotAsked };
        let (Prefix::Disk(d) | Prefix::VerbatimDisk(d)) = p.kind() else { return Names::NotAsked };
        const DRIVE_REMOTE: u32 = 4;
        const FILE_SUPPORTS_HARD_LINKS: u32 = 0x0040_0000;
        let drive = HSTRING::from(format!("{}:\\", d as char));
        let mut can = FILE_SUPPORTS_HARD_LINKS;
        // SAFETY: a null-terminated string and a number that outlive the calls.
        unsafe {
            if GetDriveTypeW(&drive) == DRIVE_REMOTE {
                return Names::NotAsked;
            }
            let _ = GetVolumeInformationW(&drive, None, None, None, Some(&mut can), None);
        }
        if can & FILE_SUPPORTS_HARD_LINKS == 0 { Names::None } else { Names::Asked }
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        if cfg!(unix) { Names::Asked } else { Names::NotAsked }
    }
}

/// A whole path as Windows takes it at any length, on a drive or a shared folder.
#[cfg(windows)]
fn long_form(whole: &Path) -> std::ffi::OsString {
    use std::path::{Component, Prefix};
    let (lead, skip) = match whole.components().next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::Disk(_) => (r"\\?\", 0),
            Prefix::UNC(..) => (r"\\?\UNC\", 2),
            _ => ("", 0),
        },
        _ => ("", 0),
    };
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let rest: Vec<u16> = whole.as_os_str().encode_wide().skip(skip).collect();
    let mut s = std::ffi::OsString::from(lead);
    s.push(std::ffi::OsString::from_wide(&rest));
    s
}

/// Sparse or compressed: it may take less room than its length.
fn holds_less(md: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const SPARSE: u32 = 0x200;
        const COMPRESSED: u32 = 0x800;
        md.file_attributes() & (SPARSE | COMPRESSED) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = md;
        false
    }
}

/// Mounts that aren't real files (Linux): skipped like a different drive.
#[cfg(unix)]
fn other_filesystem(ctx: &Ctx, md: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    md.dev() != ctx.root_dev
}

struct DirInfo {
    /// Category forced by a junk folder above, and the index of that junk entry.
    forced: Option<(&'static str, usize)>,
    in_repo: bool,
    /// Inside a JS/TS project: every `.ts` is code (see `tsniff.rs`).
    in_project: bool,
}

fn mtime_ns(md: &fs::Metadata) -> i64 {
    md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos() as i64).unwrap_or(0)
}

/// The previous scan's record for `path`, if nothing in the folder changed:
/// same modified time, same junk/repo context, and its big files unchanged.
fn unchanged<'a>(ctx: &Ctx<'a>, path: &Path, info: &DirInfo, prev: Option<&Node>) -> Option<&'a DirRec> {
    prev?;
    let rec = ctx.prev?.get(path)?;
    let md = fs::metadata(path).ok()?;
    if mtime_ns(&md) != rec.mtime || rec.forced.as_deref() != info.forced.map(|f| f.0) || rec.in_repo != info.in_repo || rec.in_project != info.in_project {
        return None;
    }
    for (name, size, mtime, _) in rec.big.iter().filter(|b| b.1 >= BIG) {
        let file = path.join(name);
        let md = fs::metadata(&file).ok()?;
        if raw_bytes(&file, &md) != Some(*size) || secs(md.modified()) != Some(*mtime) {
            return None;
        }
    }
    Some(rec)
}

/// Rebuild a folder's share of the analysis from its record.
fn acc_from(ctx: &Ctx, path: &Path, rec: &DirRec) -> Acc {
    let mut a = Acc::default();
    for (c, b, n) in &rec.cats {
        a.cats.insert(c.clone(), (*b, *n));
    }
    for (m, c, b) in &rec.months {
        *a.months.entry(m.clone()).or_default().entry(c.clone()).or_default() += b;
    }
    for (e, b, n) in &rec.exts {
        a.exts.insert(e.clone(), (*b, *n));
    }
    for (name, size, _, c) in &rec.big {
        let p = path.join(name);
        let name_l = name.to_lowercase();
        push_top(&mut a.largest, (*size, p.clone(), c.clone()), LARGEST_KEEP);
        if *size >= DUPE_MIN {
            a.dupes.entry((*size, name_l.clone())).or_default().push(p.clone());
        }
        let ext = cat::ext_of(&name_l);
        if *size >= REENCODE_MIN && cat::is_video(ext) && matches!(c.as_str(), "movies" | "tv" | "private" | "video") && !cat::name_says_efficient(&name_l) {
            a.reencode.0 += 1;
            a.reencode.1 += size;
            let r = a.reencode_dirs.entry(path.to_path_buf()).or_default();
            r.0 += 1;
            r.1 += size;
        }
    }
    for (size, name, ts) in &rec.dl {
        if ctx.now - ts > 30 * 86_400 {
            a.downloads_old.0 += 1;
            a.downloads_old.1 += size;
            push_top(&mut a.downloads_top, (*size, path.join(name)), 20);
        }
    }
    a
}

/// Register junk folders among `names` and work out each subfolder's context.
fn plan_subdirs(path: &Path, names: Vec<String>, info: &DirInfo, in_repo: bool, in_project: bool, has_cargo: bool, junk_here: &mut Vec<Junk>) -> Vec<(PathBuf, String, DirInfo)> {
    names
        .into_iter()
        .map(|fname| {
            let p = path.join(&fname);
            let mut forced = info.forced;
            if forced.is_none() {
                let path_l = cat::norm(&p.to_string_lossy());
                if let Some((kind, reason, c)) = junk_kind(&path_l, &fname.to_lowercase(), has_cargo) {
                    junk_here.push(Junk { path: p.clone(), kind: kind.into(), reason: reason.into(), bytes: 0, files: 0 });
                    // Index fixed up when merged (local index for now).
                    forced = Some((c, usize::MAX - (junk_here.len() - 1)));
                }
            }
            (p, fname, DirInfo { forced, in_repo, in_project })
        })
        .collect()
}

/// Merge a folder's share into the shared analysis and give its subfolders
/// their junk indices in the shared list.
fn commit(ctx: &Ctx, info: &DirInfo, local: Acc, junk_here: Vec<Junk>, forced_bytes: (u64, u64), subdirs: Vec<(PathBuf, String, DirInfo)>) -> Vec<(PathBuf, String, DirInfo)> {
    let mut base = 0usize;
    if !junk_here.is_empty() || !local.cats.is_empty() || forced_bytes.1 > 0 {
        let mut acc = ctx.acc.lock().unwrap();
        base = acc.junk.len();
        acc.junk.extend(junk_here);
        if let Some((_, idx)) = info.forced {
            let j = &mut acc.junk[idx];
            j.bytes += forced_bytes.0;
            j.files += forced_bytes.1;
        }
        acc.merge(local);
    }
    subdirs
        .into_iter()
        .map(|(p, n, mut i)| {
            if let Some((c, idx)) = i.forced {
                if idx > usize::MAX / 2 {
                    i.forced = Some((c, base + (usize::MAX - idx)));
                }
            }
            (p, n, i)
        })
        .collect()
}

/// Folder levels walked with rayon recursion (parallel). Below that the
/// walk goes on with an explicit stack, so a folder nested thousands deep
/// can't overflow a thread's stack (hunt B B1: ~400 levels killed the app,
/// ~175 killed `trees --mcp`).
const PAR_DEPTH: usize = 24;

/// Levels kept in the tree. Deeper folders are still read and counted, but
/// summed into one "deeper folders" entry, so everything that walks the tree
/// later (drop, saving the scan, the tree map's layout) stays shallow.
pub const TREE_DEPTH: usize = 256;

/// One folder read (or reused from the last scan), before its subfolders.
struct Visit {
    node: Node,
    own_bytes: u64,
    own_files: u64,
    own_newest: i64,
    files: Vec<Node>,
    subdirs: Vec<(PathBuf, String, DirInfo)>,
}

/// The last scan's node for subfolder `name`, if it has one.
fn prev_child<'a>(prev: Option<&'a Node>, name: &str) -> Option<&'a Node> {
    prev.and_then(|pv| pv.children.iter().find(|c| c.is_dir && c.name == name))
}

/// A folder's totals from its own files and its finished subfolders.
fn assemble(v: Visit, mut children: Vec<Node>, depth: usize) -> Node {
    let mut node = v.node;
    node.files = v.own_files + children.iter().map(|c| c.files).sum::<u64>();
    node.size = v.own_bytes + children.iter().map(|c| c.size).sum::<u64>();
    node.newest = v.own_newest.max(children.iter().map(|c| c.newest).max().unwrap_or(0));
    if depth >= TREE_DEPTH && !children.is_empty() {
        // Too deep to keep as a tree: one stand-in holds what's below.
        let n = children.len();
        children = vec![Node {
            name: format!("{n} deeper folder{}", if n == 1 { "" } else { "s" }),
            size: children.iter().map(|c| c.size).sum(),
            files: children.iter().map(|c| c.files).sum(),
            newest: children.iter().map(|c| c.newest).max().unwrap_or(0),
            aggregate: true,
            ..Default::default()
        }];
    }
    children.extend(v.files);
    children.sort_by(|a, b| b.size.cmp(&a.size));
    node.children = children;
    node
}

fn scan_dir(ctx: &Ctx, path: &Path, name: String, info: DirInfo, prev: Option<&Node>, depth: usize) -> Node {
    if depth >= PAR_DEPTH {
        return scan_deep(ctx, path.to_path_buf(), name, info, prev, depth);
    }
    let mut v = visit(ctx, path, name, info, prev);
    let subdirs = std::mem::take(&mut v.subdirs);
    let children: Vec<Node> = subdirs
        .into_par_iter()
        .map(|(p, n, i)| {
            let pc = prev_child(prev, &n);
            scan_dir(ctx, &p, n, i, pc, depth + 1)
        })
        .collect();
    assemble(v, children, depth)
}

/// The same walk with an explicit stack instead of recursion (one thread).
fn scan_deep(ctx: &Ctx, path: PathBuf, name: String, info: DirInfo, prev: Option<&Node>, depth: usize) -> Node {
    struct Frame<'p> {
        v: Visit,
        prev: Option<&'p Node>,
        depth: usize,
        pending: std::vec::IntoIter<(PathBuf, String, DirInfo)>,
        done: Vec<Node>,
    }
    fn frame(mut v: Visit, prev: Option<&Node>, depth: usize) -> Frame<'_> {
        let pending = std::mem::take(&mut v.subdirs).into_iter();
        Frame { v, prev, depth, pending, done: Vec::new() }
    }
    // Past TREE_DEPTH the last scan's nodes were summed up, so they can't
    // say which subfolders to reuse: read those folders again.
    let prev = if depth >= TREE_DEPTH { None } else { prev };
    let mut stack = vec![frame(visit(ctx, &path, name, info, prev), prev, depth)];
    loop {
        let top = stack.last_mut().expect("stack");
        if let Some((p, n, i)) = top.pending.next() {
            let d = top.depth + 1;
            let pc = if d >= TREE_DEPTH { None } else { prev_child(top.prev, &n) };
            let v = visit(ctx, &p, n, i, pc);
            stack.push(frame(v, pc, d));
        } else {
            let f = stack.pop().expect("stack");
            let node = assemble(f.v, f.done, f.depth);
            match stack.last_mut() {
                Some(parent) => parent.done.push(node),
                None => return node,
            }
        }
    }
}

/// Count all of these files, unless one was counted already under another
/// name: then the folder has to be read again.
fn count_all(ctx: &Ctx, ids: &[u128]) -> bool {
    let mut counted = ctx.counted.lock().unwrap();
    let free = !ids.iter().any(|i| counted.contains(i));
    if free {
        counted.extend(ids);
    }
    free
}

/// Read one folder (or reuse it from the last scan): its files, its own
/// totals and the subfolders still to walk.
fn visit(ctx: &Ctx, path: &Path, name: String, info: DirInfo, prev: Option<&Node>) -> Visit {
    let job = ctx.job;
    let mut node = Node { name, is_dir: true, ..Default::default() };
    let empty = |node: Node| Visit { node, own_bytes: 0, own_files: 0, own_newest: 0, files: Vec::new(), subdirs: Vec::new() };
    if job.cancel.load(Ordering::Relaxed) {
        return empty(node);
    }
    if let Some(rec) = unchanged(ctx, path, &info, prev).filter(|r| count_all(ctx, &r.ids)) {
        let prev = prev.unwrap();
        job.reused.fetch_add(1, Ordering::Relaxed);
        job.files.fetch_add(rec.file_count, Ordering::Relaxed);
        job.bytes.fetch_add(rec.file_bytes, Ordering::Relaxed);
        let names: Vec<String> = prev.children.iter().filter(|c| c.is_dir && !c.unseen).map(|c| c.name.clone()).collect();
        let mut junk_here = Vec::new();
        let subdirs = plan_subdirs(path, names, &info, rec.in_repo || prev.children.iter().any(|c| c.is_dir && c.name == ".git"), rec.in_project || rec.has_marker, rec.has_cargo, &mut junk_here);
        let subdirs = commit(ctx, &info, acc_from(ctx, path, rec), junk_here, rec.forced_bytes, subdirs);
        ctx.index.lock().unwrap().insert(path.to_path_buf(), rec.clone());
        let files: Vec<Node> = prev.children.iter().filter(|c| !c.is_dir && !c.unseen).cloned().collect();
        return Visit { node, own_bytes: rec.file_bytes, own_files: rec.file_count, own_newest: rec.newest, files, subdirs };
    }
    let dir_mtime = fs::metadata(path).map(|m| mtime_ns(&m)).unwrap_or(0);
    let rd = match fs::read_dir(path) {
        Ok(r) => r,
        Err(_) => {
            node.denied = true;
            return empty(node);
        }
    };
    job.dirs.fetch_add(1, Ordering::Relaxed);
    let entries: Vec<fs::DirEntry> = rd.flatten().collect();
    let in_repo = info.in_repo || entries.iter().any(|e| e.file_name() == ".git");
    let has_cargo = entries.iter().any(|e| e.file_name() == "Cargo.toml");
    let has_marker = entries.iter().any(|e| e.file_name().to_str().is_some_and(tsniff::is_marker));
    let in_project = info.in_project || has_marker;
    let mut tally = tsniff::Tally::default();

    let mut local = Acc::default();
    let mut files: Vec<Node> = Vec::new();
    let mut subdir_names: Vec<String> = Vec::new();
    let mut junk_here: Vec<Junk> = Vec::new();
    let mut file_bytes = 0u64;
    let mut forced_bytes = (0u64, 0u64);
    let mut rec = DirRec { mtime: dir_mtime, forced: info.forced.map(|f| f.0.to_string()), in_repo: info.in_repo, in_project: info.in_project, has_marker, has_cargo, ..Default::default() };
    let mut all_big: Vec<(String, u64, i64, String)> = Vec::new();

    #[cfg(windows)]
    let ids = (ctx.names == Names::Asked && entries.iter().any(|e| e.file_type().is_ok_and(|t| t.is_file()))).then(|| ids_in(path)).flatten();

    for e in entries {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue; // links and junctions: never followed (no loops, no double counts)
        }
        let p = e.path();
        let fname = e.file_name().to_string_lossy().into_owned();
        let name_l = fname.to_lowercase();
        if ft.is_dir() {
            #[cfg(unix)]
            if let Ok(md) = e.metadata() {
                if other_filesystem(ctx, &md) {
                    continue;
                }
            }
            subdir_names.push(fname);
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        if crate::fileops::is_cloud_only(&md) {
            continue; // cloud-only files take no space here
        }
        let mut took = raw_bytes(&p, &md);
        #[cfg(windows)]
        let id = ids.as_ref().and_then(|i| i.get(&e.file_name()).copied());
        #[cfg(unix)]
        let id = {
            use std::os::unix::fs::MetadataExt;
            Some((md.dev() as u128) << 64 | md.ino() as u128)
        };
        #[cfg(not(any(unix, windows)))]
        let id = None::<u128>;
        match id {
            Some(id) if ctx.counted.lock().unwrap().insert(id) => rec.ids.push(id),
            Some(_) => {
                took = Some(0);
                // The name that counts may go: the next scan looks here again.
                rec.mtime = 0;
            }
            // It may have another name.
            None if ctx.names == Names::Asked && md.len() > 0 => took = None,
            None => {}
        }
        let size = took.unwrap_or(md.len());
        if took.is_none() {
            ctx.unsure.fetch_add(1, Ordering::Relaxed);
        }
        if took.is_none() || md.len() >= BIG && size < BIG && holds_less(&md) {
            // Ask again next time. And it can fill up without the folder changing.
            rec.mtime = 0;
        }
        let mtime = secs(md.modified()).unwrap_or(ctx.now);
        let born = secs(md.created()).unwrap_or(mtime);
        node.newest = node.newest.max(mtime);
        file_bytes += size;
        job.files.fetch_add(1, Ordering::Relaxed);
        job.bytes.fetch_add(size, Ordering::Relaxed);

        // TypeScript and video share .ts / .mts. Junk counts as junk either
        // way, so nothing in there is opened.
        let ts_code = tsniff::ambiguous(cat::ext_of(&name_l))
            && match info.forced {
                Some(_) => in_project || tsniff::by_name(&p, &fname) == Some(Kind::Code),
                None => tsniff::scan_kind(&p, &fname, md.len(), in_project, &mut tally) == Kind::Code,
            };
        let path_l = cat::norm(&p.to_string_lossy());
        let c: String = match info.forced {
            Some((c, _)) => {
                forced_bytes.0 += size;
                forced_bytes.1 += 1;
                c.to_string()
            }
            None => cat::classify(&path_l, &name_l, ts_code, None, in_repo, &[]).to_string(),
        };
        let ce = local.cats.entry(c.clone()).or_default();
        ce.0 += size;
        ce.1 += 1;
        // When it was added: created (copying keeps modified, not created),
        // but never later than modified for files copied from elsewhere.
        *local.months.entry(cat::month_key(born.min(mtime))).or_default().entry(c.clone()).or_default() += size;
        let ext = cat::ext_of(&name_l).to_string();
        let xe = local.exts.entry(if ext.is_empty() { "(none)".into() } else { ext.clone() }).or_default();
        xe.0 += size;
        xe.1 += 1;
        push_top(&mut local.largest, (size, p.clone(), c.clone()), LARGEST_KEEP);
        all_big.push((fname.clone(), size, mtime, c.clone()));
        if size >= DUPE_MIN {
            local.dupes.entry((size, name_l.clone())).or_default().push(p.clone());
        }
        if size >= REENCODE_MIN && cat::is_video(&ext) && matches!(c.as_str(), "movies" | "tv" | "private" | "video") && !cat::name_says_efficient(&name_l) {
            local.reencode.0 += 1;
            local.reencode.1 += size;
            let r = local.reencode_dirs.entry(path.to_path_buf()).or_default();
            r.0 += 1;
            r.1 += size;
        }
        if c == "archives" && path_l.contains("\\downloads\\") {
            rec.dl.push((size, fname.clone(), mtime.max(born)));
        }
        if c == "archives" && path_l.contains("\\downloads\\") && ctx.now - mtime.max(born) > 30 * 86_400 {
            local.downloads_old.0 += 1;
            local.downloads_old.1 += size;
            push_top(&mut local.downloads_top, (size, p.clone()), 20);
        }
        files.push(Node { name: fname, size, files: 1, newest: mtime, ts_code, ..Default::default() });
    }

    if !(files.is_empty() && subdir_names.is_empty()) {
        // Show progress on the folder being read.
        if let Ok(mut cur) = job.current.try_lock() {
            *cur = path.to_string_lossy().into_owned();
        }
    }

    // What the next scan needs to skip this folder if it doesn't change.
    rec.file_bytes = file_bytes;
    rec.file_count = files.len() as u64;
    rec.newest = node.newest;
    rec.forced_bytes = forced_bytes;
    rec.cats = local.cats.iter().map(|(k, (b, n))| (k.clone(), *b, *n)).collect();
    rec.months = local.months.iter().flat_map(|(m, cs)| cs.iter().map(move |(c, b)| (m.clone(), c.clone(), *b))).collect();
    rec.exts = local.exts.iter().map(|(k, (b, n))| (k.clone(), *b, *n)).collect();
    all_big.sort_by(|a, b| b.1.cmp(&a.1));
    rec.big = all_big.into_iter().enumerate().filter(|(i, b)| *i < 5 || b.1 >= BIG).map(|(_, b)| b).collect();
    ctx.index.lock().unwrap().insert(path.to_path_buf(), rec);

    // Register junk folders found here in the shared list so their sizes can
    // be filled in as their insides are scanned; remap local indices.
    let subdirs = plan_subdirs(path, subdir_names, &info, in_repo, in_project, has_cargo, &mut junk_here);
    let subdirs = commit(ctx, &info, local, junk_here, forced_bytes, subdirs);

    let own_files = files.len() as u64;
    files.sort_by(|a, b| b.size.cmp(&a.size));
    if files.len() > FILES_PER_DIR {
        let rest: Vec<Node> = files.split_off(FILES_PER_DIR - 1);
        let n = rest.len() as u64;
        files.push(Node {
            name: format!("{n} smaller files"),
            size: rest.iter().map(|f| f.size).sum(),
            files: n,
            aggregate: true,
            newest: rest.iter().map(|f| f.newest).max().unwrap_or(0),
            ..Default::default()
        });
    }
    let own_newest = node.newest;
    Visit { node, own_bytes: file_bytes, own_files, own_newest, files, subdirs }
}

/// (capacity, free) of the volume holding `path`. Asks only that volume:
/// listing every drive waits for each one that's asleep to spin up, and for
/// mapped drives whose server is gone.
#[cfg(windows)]
pub fn volume_of(path: &Path) -> Option<(u64, u64)> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    // A folder that isn't there (yet): the one it would go in.
    path.ancestors().find_map(|p| {
        let (mut total, mut free) = (0u64, 0u64);
        // SAFETY: the path is a null-terminated string and both numbers outlive the call.
        unsafe { GetDiskFreeSpaceExW(&HSTRING::from(p.as_os_str()), None, Some(&mut total), Some(&mut free)) }.ok()?;
        Some((total, free))
    })
}

/// (capacity, free) of the volume holding `path`, matched by the longest
/// mount point that contains it.
#[cfg(not(windows))]
pub fn volume_of(path: &Path) -> Option<(u64, u64)> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = canon.to_string_lossy().to_lowercase().replace("\\\\?\\", "");
    disks
        .list()
        .iter()
        .filter(|d| s.starts_with(&d.mount_point().to_string_lossy().to_lowercase()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map(|d| (d.total_space(), d.available_space()))
}

/// Is `path` the root of a drive or mount (so the unscanned remainder of
/// the drive belongs in the map)?
pub fn is_volume_root(path: &Path) -> bool {
    path.parent().is_none()
}

/// Start a scan on a background thread. With `prev` (an earlier scan of the
/// same folder), folders that haven't changed since are reused instead of
/// read again, unless the last full walk is over FULL_EVERY old.
pub fn start(root: PathBuf, prev: Option<Arc<ScanResult>>) -> Arc<ScanJob> {
    let prev = prev.filter(|p| p.root == root && now_s() - p.full < FULL_EVERY && !p.index.is_empty());
    let job = Arc::new(test_job(root));
    let j = job.clone();
    std::thread::Builder::new()
        .name("trees-scan".into())
        .spawn(move || {
            // A copy made here, not kept shared: recycling something while this
            // runs changes the one on screen, and would have to copy it there.
            if let Some(p) = prev {
                let _ = j.prev.set(ScanResult::clone(&p));
            }
            // One that crashed is over too: it would count as scanning for good.
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&j))).ok().flatten().map(Arc::new);
            *j.result.lock().unwrap() = r.clone();
            j.done.store(true, Ordering::Release);
            // After it can be shown: a whole drive's takes a while to write.
            if let Some(r) = r {
                let _ = super::view::save_scan(&r);
            }
        })
        .expect("spawn scan");
    job
}

fn now_s() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Scan synchronously (used by `start` and by tests).
pub fn run(job: &ScanJob) -> Option<ScanResult> {
    #[cfg(test)]
    assert!(!job.root.ends_with("crashes"), "a test's crash");
    let started = now_s();
    let root = &job.root;
    let _ = job.volume.set(is_volume_root(root).then(|| volume_of(root)).flatten());
    #[cfg(unix)]
    let root_dev = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(root).map(|m| m.dev()).unwrap_or(0)
    };
    let ctx = Ctx {
        job,
        acc: Mutex::new(Acc::default()),
        now: started,
        counted: Mutex::new(HashSet::new()),
        names: names_on(root),
        prev: job.prev.get().map(|p| &p.index),
        index: Mutex::new(HashMap::new()),
        unsure: AtomicU64::new(0),
        #[cfg(unix)]
        root_dev,
    };
    let prev_tree = job.prev.get().map(|p| &p.tree);
    let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| root.display().to_string());
    let path_l = cat::norm(&root.to_string_lossy());
    let in_repo = root.ancestors().any(|a| a.join(".git").symlink_metadata().is_ok());
    let in_project = root.ancestors().skip(1).any(tsniff::has_marker);
    // A scan started inside a junk folder still counts it as junk.
    let mut tree = {
        let name_l = name.to_lowercase();
        let forced = junk_kind(&path_l, &name_l, root.parent().is_some_and(|p| p.join("Cargo.toml").exists()));
        let info = match forced {
            Some((kind, reason, c)) => {
                let mut acc = ctx.acc.lock().unwrap();
                acc.junk.push(Junk { path: root.clone(), kind: kind.into(), reason: reason.into(), bytes: 0, files: 0 });
                DirInfo { forced: Some((c, acc.junk.len() - 1)), in_repo, in_project }
            }
            None => DirInfo { forced: None, in_repo, in_project },
        };
        scan_dir(&ctx, root, name, info, prev_tree, 0)
    };
    if job.cancel.load(Ordering::Relaxed) {
        return None;
    }
    let volume = volume_of(root);
    let mut acc = ctx.acc.into_inner().unwrap();
    if is_volume_root(root) {
        if let Some((cap, free)) = volume {
            let unseen = cap.saturating_sub(free).saturating_sub(tree.size);
            // Only worth a slice when it's noticeable.
            if unseen > cap / 500 {
                tree.children.push(Node { name: "System & unreadable".into(), size: unseen, unseen: true, ..Default::default() });
                tree.children.sort_by(|a, b| b.size.cmp(&a.size));
                tree.size += unseen;
                let e = acc.cats.entry("system".into()).or_default();
                e.0 += unseen;
            }
        }
    }
    let analysis = finish(acc);
    let reused = job.reused.load(Ordering::Relaxed);
    let full = if reused == 0 { started } else { job.prev.get().map(|p| p.full).unwrap_or(started) };
    Some(ScanResult {
        root: root.clone(),
        tree,
        analysis,
        started,
        seconds: job.started.elapsed().as_secs_f64(),
        volume,
        full,
        read: job.dirs.load(Ordering::Relaxed),
        reused,
        unsure: ctx.unsure.into_inner(),
        names_unasked: ctx.names == Names::NotAsked,
        index: ctx.index.into_inner().unwrap(),
    })
}

fn finish(acc: Acc) -> Analysis {
    let mut largest: Vec<_> = acc.largest.into_iter().map(|r| r.0).collect();
    largest.sort_by(|a, b| b.0.cmp(&a.0));
    let mut dupes: Vec<Dupe> = acc
        .dupes
        .into_iter()
        .filter(|(_, v)| v.len() > 1)
        .map(|((size, name), paths)| Dupe { name, size, paths })
        .collect();
    dupes.sort_by_key(|d| Reverse(d.size * (d.paths.len() as u64 - 1)));
    dupes.truncate(100);
    let mut junk: Vec<Junk> = acc.junk.into_iter().filter(|j| j.bytes > 0).collect();
    junk.sort_by_key(|j| Reverse(j.bytes));
    let mut rd: Vec<(PathBuf, u64, u64)> = acc.reencode_dirs.into_iter().map(|(p, (n, b))| (p, n, b)).collect();
    rd.sort_by_key(|x| Reverse(x.2));
    rd.truncate(40);
    let mut dl: Vec<_> = acc.downloads_top.into_iter().map(|r| r.0).collect();
    dl.sort_by_key(|x| Reverse(x.0));
    let mut exts: Vec<(String, u64, u64)> = acc.exts.into_iter().map(|(k, (b, n))| (k, b, n)).collect();
    exts.sort_by_key(|x| Reverse(x.1));
    exts.truncate(40);
    Analysis {
        cats: acc.cats,
        months: acc.months,
        largest,
        dupes,
        junk,
        reencode: acc.reencode,
        reencode_dirs: rd,
        downloads_old: acc.downloads_old,
        downloads_top: dl,
        exts,
    }
}

/// A job to `run` on the calling thread (tests, `trees --mcp`).
pub fn test_job(root: PathBuf) -> ScanJob {
    ScanJob {
        root,
        files: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        dirs: AtomicU64::new(0),
        current: Mutex::new(String::new()),
        cancel: AtomicBool::new(false),
        done: AtomicBool::new(false),
        result: Mutex::new(None),
        started: std::time::Instant::now(),
        reused: AtomicU64::new(0),
        prev: Default::default(),
        volume: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scan_that_crashed_is_over() {
        let j = start(PathBuf::from("crashes"), None);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !j.done.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < until, "still going");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(j.result.lock().unwrap().is_none());
    }

    fn write(p: &Path, n: usize) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![1u8; n]).unwrap();
    }

    /// The new name is read first, always: it's in the folder above. Then the
    /// one below can't be taken over as it was.
    #[test]
    fn a_folder_isnt_taken_over_once_its_file_is_counted() {
        let d = std::env::temp_dir().join(format!("trees-above-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        write(&d.join("below/old.bin"), 64 << 10);
        let a = run(&job_from(&d, None)).unwrap();
        assert_eq!(a.tree.size, 64 << 10);
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::hard_link(d.join("below/old.bin"), d.join("new.bin")).unwrap();
        let b = run(&job_from(&d, Some(a))).unwrap();
        assert_eq!((b.tree.size, b.tree.files, b.reused, b.read), (64 << 10, 2, 0, 2));
        fs::remove_dir_all(&d).unwrap();
    }

    /// Windows marks a drive mounted in a folder the way it marks a junction.
    /// Followed, two drives' files could have the same number.
    #[cfg(windows)]
    #[test]
    fn a_scan_stays_on_its_drive() {
        let d = std::env::temp_dir().join(format!("trees-stays-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        write(&d.join("here/a.bin"), 1000);
        write(&d.join("elsewhere/b.bin"), 5000);
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(d.join("here").join("mounted")).arg(d.join("elsewhere")).output().unwrap();
        assert!(made.status.success() && d.join("here/mounted/b.bin").is_file());
        let r = run(&job_from(&d.join("here"), None)).unwrap();
        assert_eq!((r.tree.size, r.tree.files), (1000, 1));
        fs::remove_dir(d.join("here/mounted")).unwrap();
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_file_with_two_names_counts_once() {
        let d = std::env::temp_dir().join(format!("trees-names-{}", std::process::id()));
        // On Unix it's the room taken that counts, in whole blocks.
        let blocks = [1 << 20, 64 << 10];
        let sizes: &[usize] = if cfg!(windows) { &[1 << 20, 10] } else { &blocks };
        for (&n, gone) in sizes.iter().flat_map(|n| [(n, "a/one.bin"), (n, "b/two.bin")]) {
            let _ = fs::remove_dir_all(&d);
            for f in ["a", "b", "c", "e"] {
                fs::create_dir_all(d.join(f)).unwrap();
            }
            let bytes = |n: usize| (0..n).map(|i| (i * 7 % 251) as u8).collect::<Vec<_>>();
            let two = 2 * n as u64;
            fs::write(d.join("a/one.bin"), bytes(n)).unwrap();
            fs::hard_link(d.join("a/one.bin"), d.join("b/two.bin")).unwrap();
            fs::write(d.join("c/alike.bin"), bytes(n)).unwrap();
            let a = run(&job_from(&d, None)).unwrap();
            assert_eq!((a.tree.size, a.tree.files, a.unsure), (two, 3, 0));
            assert_eq!(a.analysis.cats.values().map(|c| c.0).sum::<u64>(), two);
            // Nothing changed: the same again.
            let b = run(&job_from(&d, Some(a))).unwrap();
            assert_eq!(b.tree.size, two);
            assert!(b.reused >= 3, "{}", b.reused);
            // A second name for a file that had one, in a folder that wasn't
            // touched and is taken over.
            fs::hard_link(d.join("c/alike.bin"), d.join("e/alike too.bin")).unwrap();
            let c = run(&job_from(&d, Some(b))).unwrap();
            assert_eq!((c.tree.size, c.tree.files), (two, 4));
            // One name goes, the file stays.
            fs::remove_file(d.join(gone)).unwrap();
            let c = run(&job_from(&d, Some(c))).unwrap();
            assert_eq!((c.tree.size, c.tree.files), (two, 3), "{n} {gone}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    #[test]
    fn files_that_may_have_more_names_are_told() {
        let d = std::env::temp_dir().join(format!("trees-names-wont-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        write(&d.join("wont-say/one.bin"), 1000);
        write(&d.join("wont-say/empty.bin"), 0);
        fs::hard_link(d.join("wont-say/one.bin"), d.join("wont-say/two.bin")).unwrap();
        write(&d.join("other/one.bin"), 1000);
        let a = run(&job_from(&d, None)).unwrap();
        assert_eq!((a.tree.size, a.unsure, a.names_unasked), (3000, 2, false));
        // Asked again, not taken over.
        let b = run(&job_from(&d, Some(a))).unwrap();
        assert_eq!((b.tree.size, b.unsure), (3000, 2));
        assert_eq!(names_on(&d), Names::Asked);
        assert_eq!(names_on(Path::new(r"\\server\share\x")), Names::NotAsked);
        let _ = fs::remove_dir_all(&d);
    }

    /// Past one answer's room, with a name of the longest kind.
    #[cfg(windows)]
    #[test]
    fn every_file_in_a_big_folder_is_told_apart() {
        let d = std::env::temp_dir().join(format!("trees-names-big-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let names: Vec<String> = (0..1500).map(|i| format!("{i:04}\u{e9}{}", "x".repeat(i % 250))).collect();
        for n in &names {
            fs::write(d.join(n), b"").unwrap();
        }
        let ids = ids_in(&d).unwrap();
        assert!(names.iter().all(|n| ids.contains_key(std::ffi::OsStr::new(n))));
        assert_eq!(names.iter().map(|n| ids[std::ffi::OsStr::new(n)]).collect::<HashSet<_>>().len(), names.len());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_volume_is_found_from_any_folder_on_it() {
        let d = std::env::temp_dir();
        let (total, free) = volume_of(&d).unwrap();
        assert!(total > 0 && free <= total);
        assert_eq!(volume_of(&d.join("not-there/at-all")).map(|v| v.0), Some(total));
    }

    #[test]
    fn builds_tree_and_analysis() {
        let d = std::env::temp_dir().join(format!("trees-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        write(&d.join("Movies/Heat (1995).mkv"), 400_000);
        write(&d.join("proj/.git/HEAD"), 10);
        write(&d.join("proj/node_modules/pkg/index.js"), 50_000);
        write(&d.join("proj/src/main.rs"), 1_000);
        for i in 0..60 {
            write(&d.join(format!("many/f{i}.txt")), 100 + i);
        }
        let job = test_job(d.clone());
        let r = run(&job).unwrap();
        let t = &r.tree;
        // Sizes on disk are rounded up to blocks on Linux, so compare loosely.
        assert!(t.size >= 400_000 + 50_000 + 1_000);
        assert_eq!(t.files, 1 + 1 + 1 + 1 + 60);
        assert_eq!(t.children[0].name, "Movies", "biggest first");
        let many = t.children.iter().find(|c| c.name == "many").unwrap();
        assert_eq!(many.children.len(), FILES_PER_DIR);
        let agg = many.children.iter().find(|c| c.aggregate).unwrap();
        assert_eq!(agg.files, 60 - (FILES_PER_DIR as u64 - 1));
        assert_eq!(many.files, 60);
        // node_modules counted as build junk with its size.
        let j = r.analysis.junk.iter().find(|j| j.kind == "build").unwrap();
        assert!(j.path.ends_with("node_modules") && j.files == 1 && j.bytes >= 50_000);
        // Saved scans round-trip (the space view reopens from them).
        let bytes = bincode::serialize(&r).unwrap();
        let back: ScanResult = bincode::deserialize(&bytes).unwrap();
        assert_eq!((back.tree.size, back.tree.files, back.analysis.junk.len()), (t.size, t.files, r.analysis.junk.len()));
        assert!(r.analysis.cats.get("buildjunk").is_some_and(|c| c.1 == 1));
        assert!(r.analysis.cats.get("movies").is_some_and(|c| c.1 == 1));
        assert!(r.analysis.cats.get("code").is_some(), "files in a git repo count as code");
        assert_eq!(r.analysis.largest[0].1, d.join("Movies/Heat (1995).mkv"));
        assert!(!r.analysis.months.is_empty());
        assert!(job.files.load(Ordering::Relaxed) == 64);
        fs::remove_dir_all(&d).unwrap();
    }

    fn job_from(root: &Path, prev: Option<ScanResult>) -> ScanJob {
        let j = test_job(root.to_path_buf());
        if let Some(p) = prev {
            let _ = j.prev.set(p);
        }
        j
    }

    /// Half-finished downloads made one drive look 700 GB fuller than it was.
    #[cfg(windows)]
    #[test]
    fn a_reserved_but_empty_file_counts_what_it_takes() {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::windows::io::AsRawHandle;
        let d = std::env::temp_dir().join(format!("trees-sparse-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("plain.bin"), vec![1u8; 5000]).unwrap();
        let sparse = |p: PathBuf, len: u64| {
            let f = fs::File::create(p).unwrap();
            let mut n = 0;
            const FSCTL_SET_SPARSE: u32 = 0x900C4;
            unsafe { windows::Win32::System::IO::DeviceIoControl(windows::Win32::Foundation::HANDLE(f.as_raw_handle()), FSCTL_SET_SPARSE, None, 0, None, 0, Some(&mut n), None) }.unwrap();
            f.set_len(len).unwrap();
            f
        };
        let mut f = sparse(d.join("half.mkv"), 3 << 30);
        f.write_all(&[1; 100_000]).unwrap();
        f.sync_all().unwrap();
        let size = |r: &ScanResult| r.tree.children.iter().find(|c| c.name == "half.mkv").unwrap().size;
        let job = test_job(d.clone());
        let a = run(&job).unwrap();
        assert!((100_000..1 << 20).contains(&size(&a)), "{}", size(&a));
        assert_eq!(a.tree.size, size(&a) + 5000);
        // However the path is written.
        let odd = d.join("x").join("..").join("half.mkv");
        assert_eq!(raw_bytes(&odd, &fs::metadata(d.join("half.mkv")).unwrap()), Some(size(&a)));
        assert_eq!(a.unsure, 0);
        // More arrives; the folder itself doesn't change.
        f.seek(SeekFrom::Start(1 << 30)).unwrap();
        f.write_all(&vec![1; 8 << 20]).unwrap();
        f.sync_all().unwrap();
        let before = size(&a);
        let job = test_job(d.clone());
        let _ = job.prev.set(a);
        let b = run(&job).unwrap();
        assert!(size(&b) >= before + (8 << 20), "{}", size(&b));
        drop(f);
        // Windows won't say for these two: their length counts, and the scan
        // tells, also the next time.
        fs::rename(d.join("half.mkv"), d.join("wont-say.mkv")).unwrap();
        fs::create_dir(d.join("sub")).unwrap();
        drop(sparse(d.join("sub/wont-say.mkv"), 1 << 20));
        let c = run(&job_from(&d, Some(b))).unwrap();
        assert_eq!((c.unsure, c.tree.size), (2, (3 << 30) + (1 << 20) + 5000));
        let e = run(&job_from(&d, Some(c))).unwrap();
        assert_eq!((e.unsure, e.read), (2, 2));
        fs::rename(d.join("wont-say.mkv"), d.join("half.mkv")).unwrap();
        fs::rename(d.join("sub/wont-say.mkv"), d.join("sub/other.mkv")).unwrap();
        assert_eq!(run(&job_from(&d, Some(e))).unwrap().unsure, 0);
        // A path far too long for a plain call.
        let deep = d.join("a".repeat(200)).join("b".repeat(200));
        fs::create_dir_all(&deep).unwrap();
        fs::rename(d.join("half.mkv"), deep.join("half.mkv")).unwrap();
        let md = fs::metadata(deep.join("half.mkv")).unwrap();
        assert!(raw_bytes(&deep.join("half.mkv"), &md).is_some_and(|n| n < 1 << 30));
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    #[test]
    fn long_paths_get_the_form_windows_takes() {
        let f = |p: &str| long_form(Path::new(p)).into_string().unwrap();
        assert_eq!(f(r"F:\a\b.mkv"), r"\\?\F:\a\b.mkv");
        assert_eq!(f(r"\\nas\films\b.mkv"), r"\\?\UNC\nas\films\b.mkv");
        assert_eq!(f(r"\\?\F:\a"), r"\\?\F:\a", "it has it already");
    }

    #[test]
    fn quick_rescan_reads_only_changed_folders_and_matches_a_full_scan() {
        let d = std::env::temp_dir().join(format!("trees-inc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        write(&d.join("Movies/a.mkv"), 300_000);
        write(&d.join("proj/.git/HEAD"), 10);
        write(&d.join("proj/node_modules/pkg/index.js"), 50_000);
        write(&d.join("Docs/x/y/z.txt"), 2_000);
        write(&d.join("VMs/disk.vhdx"), (BIG + 1) as usize);
        for i in 0..60 {
            write(&d.join(format!("many/f{i}.txt")), 100 + i);
        }
        let r1 = run(&job_from(&d, None)).unwrap();
        assert_eq!(r1.reused, 0);
        assert_eq!(r1.full, r1.started);

        // Nothing changed: every folder is reused, same totals.
        let r2 = run(&job_from(&d, Some(r1.clone()))).unwrap();
        assert_eq!(r2.read, 0, "an unchanged tree reads no folders");
        assert_eq!((r2.tree.size, r2.tree.files), (r1.tree.size, r1.tree.files));
        assert_eq!(r2.full, r1.full, "a quick rescan keeps the time of the last full walk");

        // One new file in Docs/x, one big file grown in place (its folder's time doesn't change).
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&d.join("Docs/x/new.mp4"), 120_000);
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new().append(true).open(d.join("VMs/disk.vhdx")).unwrap();
            f.write_all(&[7u8; 4096]).unwrap();
        }
        let r3 = run(&job_from(&d, Some(r2.clone()))).unwrap();
        let full = run(&job_from(&d, None)).unwrap();
        assert_eq!(r3.read, 2, "only Docs/x and VMs are read again");
        assert_eq!((r3.tree.size, r3.tree.files), (full.tree.size, full.tree.files));
        let cats = |r: &ScanResult| {
            let mut v: Vec<_> = r.analysis.cats.iter().map(|(k, v)| (k.clone(), *v)).collect();
            v.sort();
            v
        };
        assert_eq!(cats(&r3), cats(&full));
        let junk = |r: &ScanResult| r.analysis.junk.iter().map(|j| (j.path.clone(), j.bytes, j.files)).collect::<Vec<_>>();
        assert_eq!(junk(&r3), junk(&full), "junk folders keep their sizes when reused");
        assert_eq!(r3.analysis.largest.first(), full.analysis.largest.first());
        let many = r3.tree.children.iter().find(|c| c.name == "many").unwrap();
        assert_eq!(many.children.len(), FILES_PER_DIR, "reused folders keep their file nodes");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn typescript_is_not_counted_as_video() {
        let d = std::env::temp_dir().join(format!("trees-scants-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let mut packets = vec![0u8; 188 * 40];
        packets.iter_mut().step_by(188).for_each(|b| *b = 0x47);
        let text = "export const a = 1;\n".repeat(200);
        for p in ["rec", "loose", "proj/src/deep", "mixed"] {
            fs::create_dir_all(d.join(p)).unwrap();
        }
        fs::write(d.join("rec/news.ts"), &packets).unwrap();
        fs::write(d.join("rec/clip.MTS"), &packets).unwrap();
        fs::write(d.join("loose/util.ts"), &text).unwrap();
        fs::write(d.join("loose/types.d.ts"), &text).unwrap();
        fs::write(d.join("proj/package.json"), "{}").unwrap();
        fs::write(d.join("proj/src/deep/app.ts"), &text).unwrap();
        fs::write(d.join("mixed/show.ts"), &packets).unwrap();
        // The temp folder may itself be inside a project: then all is code.
        let above = d.ancestors().any(tsniff::has_marker);
        let check = |r: &ScanResult| {
            if above {
                return;
            }
            assert_eq!(r.analysis.cats.get("video").map(|c| c.1), Some(3), "{:?}", r.analysis.cats);
            let kind = |path: &[&str]| {
                let names: Vec<String> = path.iter().map(|s| s.to_string()).collect();
                crate::treemap::file_kind(r.tree.at(&names).unwrap()).unwrap()
            };
            assert_eq!(kind(&["rec", "news.ts"]), Kind::Video);
            assert_eq!(kind(&["loose", "util.ts"]), Kind::Code);
            assert_eq!(kind(&["proj", "src", "deep", "app.ts"]), Kind::Code);
        };
        let r1 = run(&job_from(&d, None)).unwrap();
        check(&r1);
        let r2 = run(&job_from(&d, Some(r1.clone()))).unwrap();
        assert_eq!(r2.read, 0, "nothing changed: reused");
        check(&r2);
        // A project file added above: the folders below are read again.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(d.join("mixed/tsconfig.json"), "{}").unwrap();
        fs::write(d.join("tsconfig.json"), "{}").unwrap();
        let r3 = run(&job_from(&d, Some(r2))).unwrap();
        assert!(r3.analysis.cats.get("video").is_none(), "{:?}", r3.analysis.cats);
        fs::remove_dir_all(&d).unwrap();
    }

    /// `TREES_BENCH_DIR=F:\dev cargo test --release bench_quick_rescan -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_quick_rescan() {
        let d = PathBuf::from(std::env::var("TREES_BENCH_DIR").expect("set TREES_BENCH_DIR"));
        let t = std::time::Instant::now();
        let full = run(&job_from(&d, None)).unwrap();
        let tf = t.elapsed();
        let t = std::time::Instant::now();
        let quick = run(&job_from(&d, Some(full.clone()))).unwrap();
        let tq = t.elapsed();
        println!("full: {} folders, {} files in {:.2?}; quick: read {} reused {} in {:.2?}; sizes {} vs {}", full.read, full.tree.files, tf, quick.read, quick.reused, tq, full.tree.size, quick.tree.size);
    }

    #[test]
    fn remove_fixes_sizes_up_the_chain() {
        let mut root = Node { name: "r".into(), size: 30, files: 3, is_dir: true, ..Default::default() };
        let mut a = Node { name: "a".into(), size: 20, files: 2, is_dir: true, ..Default::default() };
        a.children = vec![Node { name: "x".into(), size: 15, files: 1, ..Default::default() }, Node { name: "y".into(), size: 5, files: 1, ..Default::default() }];
        root.children = vec![a, Node { name: "b".into(), size: 10, files: 1, ..Default::default() }];
        assert_eq!(root.remove(&["a".into(), "x".into()]), Some(15));
        assert_eq!((root.size, root.files), (15, 2));
        assert_eq!(root.at(&["a".into()]).unwrap().size, 5);
        assert!(root.remove(&["nope".into()]).is_none());
    }
}
