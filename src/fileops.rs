//! Copy, move, recycle and delete, on a background thread with progress,
//! cancel, Explorer-style conflict questions, and undo.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use anyhow::{bail, Context, Result};

use crate::entries::unique_name;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpKind {
    Copy,
    Move,
    Recycle,
    Delete,
    Undo,
}

impl OpKind {
    pub fn verb(self) -> &'static str {
        match self {
            OpKind::Copy => "Copying",
            OpKind::Move => "Moving",
            OpKind::Recycle => "Moving to Recycle Bin",
            OpKind::Delete => "Deleting",
            OpKind::Undo => "Undoing",
        }
    }
}

/// What to do when the destination already has an item of that name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    /// The old item goes to the Recycle Bin first.
    Replace,
    /// There's no Recycle Bin to take the old item: it's deleted for good
    /// once the new one is in place. Only ever the user's explicit choice.
    ReplacePermanently,
    Skip,
    KeepBoth,
}

#[derive(Default)]
struct Ask {
    /// The clash waiting for an answer: (source, existing destination).
    pending: Option<(PathBuf, PathBuf)>,
    /// The existing item can't go to the Recycle Bin (network folder, USB stick...).
    no_bin: bool,
    answer: Option<(Conflict, bool)>,
    /// Set by "do this for all".
    always: Option<Conflict>,
}

/// Shared between the worker thread and the UI.
pub struct Progress {
    pub kind: OpKind,
    pub total_bytes: AtomicU64,
    pub done_bytes: AtomicU64,
    pub total_items: AtomicU64,
    pub done_items: AtomicU64,
    pub current: Mutex<String>,
    pub cancel: AtomicBool,
    pub finished: AtomicBool,
    pub errors: Mutex<Vec<String>>,
    /// What was done, for undo and for selecting the results afterwards.
    pub done: Mutex<Vec<(PathBuf, PathBuf)>>,
    /// What undo has to reverse, in order (copies and moves). Folders that
    /// were merged into aren't in here: only what went into them is.
    steps: Mutex<Vec<Step>>,
    /// The latest step whose old item went to the Recycle Bin, per target.
    binned: Mutex<HashMap<String, usize>>,
    /// Items inside a folder that couldn't be copied, and why. Their
    /// originals are always still there.
    skipped: Mutex<Vec<(PathBuf, String)>>,
    /// Originals of a move that were copied but couldn't be removed.
    kept: Mutex<Vec<(PathBuf, String)>>,
    /// How many items were replaced for good (never offered for undo).
    pub replaced_for_good: AtomicU64,
    /// The folders in `done` that went into one already there.
    pub merged: Mutex<Vec<PathBuf>>,
    /// What an undo really moved back: (from, to).
    pub back: Mutex<Vec<(PathBuf, PathBuf)>>,
    /// Cache and temp folders that couldn't go as a whole: what went from
    /// inside them (also in `done`), and what stayed.
    pub emptied: Mutex<Vec<Emptied>>,
    /// What a failed undo left to do, to try again.
    pub again: Mutex<Option<Undo>>,
    ask: Mutex<Ask>,
    cv: Condvar,
    pub started: std::time::Instant,
}

/// A cache or temp folder of which only a part could go.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Emptied {
    pub folder: PathBuf,
    pub went: u64,
    pub stayed: u64,
    pub files_stayed: u64,
}

impl Progress {
    fn new(kind: OpKind) -> Arc<Self> {
        Arc::new(Self {
            kind,
            total_bytes: AtomicU64::new(0),
            done_bytes: AtomicU64::new(0),
            total_items: AtomicU64::new(0),
            done_items: AtomicU64::new(0),
            current: Mutex::new(String::new()),
            cancel: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            errors: Mutex::new(Vec::new()),
            done: Mutex::new(Vec::new()),
            steps: Mutex::new(Vec::new()),
            binned: Mutex::new(HashMap::new()),
            skipped: Mutex::new(Vec::new()),
            kept: Mutex::new(Vec::new()),
            merged: Mutex::new(Vec::new()),
            back: Mutex::new(Vec::new()),
            replaced_for_good: AtomicU64::new(0),
            emptied: Mutex::new(Vec::new()),
            again: Mutex::new(None),
            ask: Mutex::new(Ask::default()),
            cv: Condvar::new(),
            started: std::time::Instant::now(),
        })
    }

    pub fn fraction(&self) -> f32 {
        let t = self.total_bytes.load(Ordering::Relaxed);
        if t > 0 {
            return (self.done_bytes.load(Ordering::Relaxed) as f64 / t as f64).min(1.0) as f32;
        }
        let ti = self.total_items.load(Ordering::Relaxed);
        if ti > 0 {
            (self.done_items.load(Ordering::Relaxed) as f64 / ti as f64).min(1.0) as f32
        } else {
            0.0
        }
    }

    /// A clash waiting for the user, if any.
    pub fn pending_conflict(&self) -> Option<(PathBuf, PathBuf)> {
        self.ask.lock().unwrap().pending.clone()
    }

    /// True when the clash waiting for an answer can only be replaced for
    /// good: offer `ReplacePermanently` (and say so), not `Replace`.
    pub fn replace_is_permanent(&self) -> bool {
        let a = self.ask.lock().unwrap();
        a.pending.is_some() && a.no_bin
    }

    pub fn answer(&self, c: Conflict, for_all: bool) {
        let mut a = self.ask.lock().unwrap();
        a.answer = Some((c, for_all));
        self.cv.notify_all();
    }

    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        // Wake a worker that's waiting on a conflict answer.
        let mut a = self.ask.lock().unwrap();
        a.answer.get_or_insert((Conflict::Skip, true));
        self.cv.notify_all();
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Ask what to do about a clash (or use the "for all" answer). `no_bin`:
    /// the existing item can't go to the Recycle Bin, so "Replace" for all
    /// isn't enough: deleting for good needs its own answer.
    fn resolve(&self, src: &Path, dst: &Path, no_bin: bool) -> Conflict {
        let mut a = self.ask.lock().unwrap();
        match a.always {
            Some(Conflict::Replace) if no_bin => {}
            Some(c) => return c,
            None => {}
        }
        a.pending = Some((src.to_path_buf(), dst.to_path_buf()));
        a.no_bin = no_bin;
        a.answer = None;
        while a.answer.is_none() {
            if self.cancelled() {
                a.answer = Some((Conflict::Skip, true));
                break;
            }
            a = self.cv.wait(a).unwrap();
        }
        let (c, all) = a.answer.take().unwrap();
        a.pending = None;
        if all {
            a.always = Some(c);
        }
        c
    }

    fn skip(&self, path: PathBuf, why: impl std::fmt::Display) {
        self.skipped.lock().unwrap().push((path, why.to_string()));
    }

    /// Records a finished item for undo, and for selecting it afterwards.
    fn finished_item(&self, src: &Path, target: &Path, replaced: bool) {
        self.done.lock().unwrap().push((src.to_path_buf(), target.to_path_buf()));
        self.add_step(src, target, true, replaced);
    }

    fn add_step(&self, src: &Path, target: &Path, arrived: bool, replaced: bool) {
        let mut steps = self.steps.lock().unwrap();
        if replaced {
            self.binned.lock().unwrap().insert(path_key(target), steps.len());
        }
        steps.push(Step { from: src.to_path_buf(), to: target.to_path_buf(), arrived, replaced, pick: None });
    }

    /// The same name can be replaced twice in one job (two sources with the
    /// same name). Before the second one goes to the Recycle Bin, note which
    /// entry the first one is: afterwards they'd look alike.
    fn pin_replaced(&self, target: &Path) {
        let Some(&i) = self.binned.lock().unwrap().get(&path_key(target)) else { return };
        if let Some(pick) = bin::picks(&[target.to_path_buf()]).ok().and_then(|mut v| v.pop().flatten()) {
            self.steps.lock().unwrap()[i].pick = Some(pick);
        }
    }

    /// One message for everything left out, first in the list of errors
    /// (the toast shows the first).
    fn report_leftovers(&self) {
        let moving = self.kind == OpKind::Move;
        let kept = self.kept.lock().unwrap();
        if !kept.is_empty() {
            let n = kept.len();
            let head = format!("{n} original{} couldn't be removed after copying, so {} in both places:", plural(n), if n == 1 { "it's" } else { "they're" });
            self.errors.lock().unwrap().insert(0, list_problems(&head, &kept));
        }
        let skipped = self.skipped.lock().unwrap();
        if !skipped.is_empty() {
            let n = skipped.len();
            let head = if moving {
                format!("Skipped {n} item{} that couldn't be moved (the original{} still there):", plural(n), if n == 1 { " is" } else { "s are" })
            } else {
                format!("Skipped {n} item{} that couldn't be copied:", plural(n))
            };
            self.errors.lock().unwrap().insert(0, list_problems(&head, &skipped));
        }
    }

    fn error(&self, e: impl std::fmt::Display) {
        self.errors.lock().unwrap().push(e.to_string());
    }

    /// Runs a job's work and marks it finished whatever happens: one that
    /// crashed would otherwise count as running until trees is closed.
    fn work(&self, f: impl FnOnce()) {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
            // What it held when it stopped is still good to read.
            self.current.clear_poison();
            self.errors.clear_poison();
            self.done.clear_poison();
            self.steps.clear_poison();
            self.binned.clear_poison();
            self.skipped.clear_poison();
            self.kept.clear_poison();
            self.again.clear_poison();
            self.emptied.clear_poison();
            self.ask.clear_poison();
            self.error("Something went wrong in trees, so this stopped early. Look at the folder to see what was done.");
        }
        self.finished.store(true, Ordering::Release);
    }
}

/// "head", up to eight names, and the first reason.
fn list_problems(head: &str, items: &[(PathBuf, String)]) -> String {
    const NAMES: usize = 8;
    let mut s = head.to_string();
    for (p, _) in items.iter().take(NAMES) {
        s += &format!("\n{}", display_name(p));
    }
    if items.len() > NAMES {
        s += &format!("\nand {} more", items.len() - NAMES);
    }
    if let Some((_, why)) = items.first() {
        s += &format!("\n({why})");
    }
    s
}

/// Start an operation on its own thread. `dest` is the target folder for
/// copy and move. `same_folder_keeps_both`: pasting into the folder the
/// items came from makes "name (2)" copies instead of asking.
pub fn start(kind: OpKind, sources: Vec<PathBuf>, dest: Option<PathBuf>) -> Arc<Progress> {
    let p = Progress::new(kind);
    let job = p.clone();
    std::thread::Builder::new()
        .name("trees-fileop".into())
        // Copies walk folders recursively: room for very deep trees.
        .stack_size(64 << 20)
        .spawn(move || job.work(|| run(&job, kind, &sources, dest.as_deref())))
        .expect("spawn file op");
    p
}

/// Undo something on its own thread. `after`: undos still running. This one
/// waits for them, because each expects the later ones to be undone already.
pub fn start_undo(u: Undo, after: Vec<Arc<Progress>>) -> Arc<Progress> {
    let p = Progress::new(OpKind::Undo);
    p.total_items.store(1, Ordering::Relaxed);
    *p.current.lock().unwrap() = u.label();
    let job = p.clone();
    std::thread::Builder::new()
        .name("trees-undo".into())
        .stack_size(64 << 20)
        .spawn(move || {
            job.work(|| {
                while !job.cancelled() && after.iter().any(|a| !a.finished.load(Ordering::Acquire)) {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                if job.cancelled() {
                    return; // before it began: nothing was touched
                }
                let mut back = Vec::new();
                let result = u.clone().apply_noting(&mut back);
                *job.back.lock().unwrap() = back;
                match result {
                    Ok(()) => job.done.lock().unwrap().push((PathBuf::new(), PathBuf::new())),
                    Err(e) => {
                        *job.again.lock().unwrap() = u.left();
                        job.error(format!("{e:#}"));
                    }
                }
            })
        })
        .expect("spawn undo");
    p
}

/// Moves items to the Recycle Bin. `done` gets only what really went.
fn recycle(p: &Progress, sources: &[PathBuf]) {
    p.total_items.store(sources.len() as u64, Ordering::Relaxed);
    // One call for the batch: on Windows that's one shell operation,
    // so Explorer's "Undo delete" and the Recycle Bin see it together.
    *p.current.lock().unwrap() = format!("{} item{}", sources.len(), plural(sources.len()));
    let there: Vec<&PathBuf> = sources.iter().filter(|s| present(s)).collect();
    let went = |v: Vec<PathBuf>| {
        p.done_items.fetch_add(v.len() as u64, Ordering::Relaxed);
        p.done.lock().unwrap().extend(v.into_iter().map(|s| (s, PathBuf::new())));
    };
    let Err(first) = bin::delete_all(sources) else { return went(sources.to_vec()) };
    // Some went, and can be undone. Each of the others has its own reason.
    let (left, gone): (Vec<&PathBuf>, Vec<&PathBuf>) = there.into_iter().partition(|s| present(s));
    went(gone.into_iter().cloned().collect());
    if left.is_empty() {
        p.error(format!("Couldn't move everything to the Recycle Bin: {first}"));
    }
    for s in left {
        if p.cancelled() {
            return;
        }
        *p.current.lock().unwrap() = display_name(s);
        let Err(e) = bin::delete(s) else {
            went(vec![s.clone()]);
            continue;
        };
        let held = matches!(bin::why(&e), Some(Why::InUse | Why::Denied));
        if held && is_folder(s) && is_cache(s) {
            let mut part = Emptied { folder: s.clone(), ..Default::default() };
            went(empty_inside(p, s, &mut part));
            p.error(part.says());
            p.emptied.lock().unwrap().push(part);
        } else {
            p.error(format!("{} wasn't moved to the Recycle Bin: {e}", display_name(s)));
        }
    }
}

fn is_folder(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

/// A folder whose files mean nothing to each other: some may go without the rest.
fn is_cache(p: &Path) -> bool {
    crate::space::categories::cache_dir(&crate::space::categories::norm(&p.to_string_lossy()), &display_name(p).to_lowercase()).is_some()
}

/// Files in and below it, and their size. Links aren't followed.
fn weigh(p: &Path) -> (u64, u64) {
    let mut all = (0, 0);
    let mut todo = vec![p.to_path_buf()];
    while let Some(q) = todo.pop() {
        let Ok(m) = fs::symlink_metadata(&q) else { continue };
        if is_folder(&q) {
            todo.extend(fs::read_dir(&q).into_iter().flatten().flatten().map(|e| e.path()));
        } else {
            all = (all.0 + 1, all.1 + m.len());
        }
    }
    all
}

/// Moves what it can from inside a folder that itself can't go. Returns what went.
fn empty_inside(p: &Progress, dir: &Path, part: &mut Emptied) -> Vec<PathBuf> {
    let inside: Vec<_> = fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).map(|k| (weigh(&k), k)).collect();
    let paths: Vec<&PathBuf> = inside.iter().map(|k| &k.1).collect();
    let all = paths.is_empty() || (!p.cancelled() && bin::delete_all(&paths).is_ok());
    let mut went = Vec::new();
    for ((files, bytes), k) in inside {
        if all || !present(&k) {
            part.went += bytes;
            went.push(k);
        } else if is_folder(&k) && !p.cancelled() {
            went.extend(empty_inside(p, &k, part));
        } else {
            part.stayed += bytes;
            part.files_stayed += files;
        }
    }
    went
}

impl Emptied {
    /// What a person needs to know: what went, what didn't, and what helps.
    pub fn says(&self) -> String {
        use crate::entries::human_size;
        let name = display_name(&self.folder);
        // "NVIDIA DXCache": many programs have a folder called Cache.
        let of = self.folder.parent().map(display_name).filter(|o| !o.is_empty());
        let name = of.map_or(name.clone(), |o| format!("{o} {name}"));
        let shaders = matches!(display_name(&self.folder).to_lowercase().as_str(), "dxcache" | "glcache" | "shadercache");
        let close = if shaders { "Close games and other programs that use the graphics card" } else { "Close the programs that use it" };
        if self.went == 0 {
            return format!("{name} couldn't be cleared: it's in use. {close}, then try again.");
        }
        if self.files_stayed == 0 {
            return format!("{name}: {} moved to the Recycle Bin. The empty folder is in use, so it stayed.", human_size(self.went));
        }
        let n = self.files_stayed as usize;
        format!("{name}: {} moved to the Recycle Bin. {} stayed, in {n} file{} in use. {close}, then try again.", human_size(self.went), human_size(self.stayed), plural(n))
    }
}

/// Why something couldn't go to the Recycle Bin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    InUse,
    Denied,
    /// No bin there, or it won't take this item.
    NoRoom,
    Gone,
}

impl Why {
    /// From Windows' own number for it.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn of(code: i32) -> Option<Why> {
        Some(match code as u32 {
            // COPYENGINE_E_SHARING_VIOLATION_*, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
            0x8027_0027 | 0x8027_0028 | 0x8007_0020 | 0x8007_0021 => Why::InUse,
            // COPYENGINE_E_ACCESS_DENIED_*, ..._READONLY, ERROR_ACCESS_DENIED
            0x8027_0021 | 0x8027_0022 | 0x8027_003F | 0x8007_0005 => Why::Denied,
            // COPYENGINE_E_PATH_NOT_FOUND_*, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND
            0x8027_0023 | 0x8027_0024 | 0x8007_0002 | 0x8007_0003 => Why::Gone,
            _ => return None,
        })
    }

    fn says(self) -> &'static str {
        match self {
            Why::InUse => "it's in use. Close the program that has it open and try again.",
            Why::Denied => "Windows doesn't allow it. It may belong to another user or to Windows itself.",
            Why::NoRoom => "the Recycle Bin there can't take it: there is none, or it's too big for it.",
            Why::Gone => "it isn't there any more.",
        }
    }
}

/// An error from the Recycle Bin in words, with the reason where it's known.
#[derive(Debug)]
struct BinError {
    why: Option<Why>,
    text: String,
}

impl std::fmt::Display for BinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for BinError {}

/// The crate's own message is a debug print.
#[cfg_attr(test, allow(dead_code))]
fn in_words(e: trash::Error) -> BinError {
    let why = match &e {
        #[cfg(windows)]
        trash::Error::Os { code, .. } if no_room(*code) => Some(Why::NoRoom),
        trash::Error::Os { code, .. } => Why::of(*code),
        // The shell gave up without naming an item or a reason.
        trash::Error::Unknown { .. } if cfg!(windows) => Some(Why::NoRoom),
        _ => None,
    };
    let text = match (&e, why) {
        // "No bin" is a guess there.
        (trash::Error::Unknown { .. }, _) if cfg!(windows) => "Windows didn't say why.".into(),
        (trash::Error::Unknown { description }, _) => description.clone(),
        (_, Some(w)) => w.says().into(),
        (trash::Error::Os { description, .. }, _) => {
            // "windows error: <path>: <what happened> (0x…)"
            let d = description.trim_start_matches("windows error: ");
            let d = d.rfind(": ").map_or(d, |i| &d[i + 2..]);
            d.split(" (0x").next().unwrap_or(d).to_string()
        }
        (trash::Error::CouldNotAccess { target }, _) => format!("{target} can't be read"),
        _ => std::error::Error::source(&e).map_or("it didn't work".into(), |s| s.to_string()),
    };
    BinError { why, text }
}

/// The bin wouldn't take the item (no bin on that drive, or too big for it).
#[cfg(windows)]
fn no_room(code: i32) -> bool {
    use windows::Win32::UI::Shell::{COPYENGINE_E_RECYCLE_BIN_NOT_FOUND, COPYENGINE_E_RECYCLE_FORCE_NUKE, COPYENGINE_E_RECYCLE_PATH_TOO_LONG, COPYENGINE_E_RECYCLE_SIZE_TOO_BIG};
    [COPYENGINE_E_RECYCLE_BIN_NOT_FOUND, COPYENGINE_E_RECYCLE_FORCE_NUKE, COPYENGINE_E_RECYCLE_PATH_TOO_LONG, COPYENGINE_E_RECYCLE_SIZE_TOO_BIG].iter().any(|c| c.0 == code)
}

fn run(p: &Progress, kind: OpKind, sources: &[PathBuf], dest: Option<&Path>) {
    match kind {
        OpKind::Recycle => {
            recycle(p, sources);
        }
        OpKind::Delete => {
            p.total_items.store(sources.len() as u64, Ordering::Relaxed);
            for s in sources {
                if p.cancelled() {
                    break;
                }
                *p.current.lock().unwrap() = display_name(s);
                let r = if fs::symlink_metadata(s).map(|m| m.is_dir()).unwrap_or(false) { fs::remove_dir_all(s) } else { fs::remove_file(s) };
                match r {
                    Ok(()) => p.done.lock().unwrap().push((s.clone(), PathBuf::new())),
                    Err(e) => p.error(format!("{}: {e}", s.display())),
                }
                p.done_items.fetch_add(1, Ordering::Relaxed);
            }
        }
        OpKind::Copy | OpKind::Move => {
            let Some(dest) = dest else { return };
            // Measure first so the bar means something (moves on the same
            // drive are renames, which take no time, but measuring is cheap).
            let mut total = 0;
            for s in sources {
                total += tree_size(s);
            }
            p.total_bytes.store(total, Ordering::Relaxed);
            p.total_items.store(sources.len() as u64, Ordering::Relaxed);
            for s in sources {
                if p.cancelled() {
                    break;
                }
                if let Err(e) = transfer(p, kind, s, dest) {
                    p.error(format!("{}: {e:#}", display_name(s)));
                }
                p.done_items.fetch_add(1, Ordering::Relaxed);
            }
            p.report_leftovers();
        }
        OpKind::Undo => {} // start_undo
    }
}

fn display_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

/// Bytes under a path (files only; doesn't follow links).
pub fn tree_size(p: &Path) -> u64 {
    let Ok(m) = fs::symlink_metadata(p) else { return 0 };
    if m.is_dir() {
        fs::read_dir(p).map(|rd| rd.flatten().map(|e| tree_size(&e.path())).sum()).unwrap_or(0)
    } else {
        m.len()
    }
}

/// True when `inner` is `outer` or somewhere inside it.
pub fn is_within(inner: &Path, outer: &Path) -> bool {
    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(inner).starts_with(canon(outer))
}

/// Something is at `p`, even a link to nowhere (`Path::exists` follows links).
fn present(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

/// A real folder, not a link to one.
fn real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// Paths as map keys: Windows names ignore case, and `/` is `\`.
fn path_key(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) { s.to_lowercase().replace('/', "\\") } else { s.into_owned() }
}

/// `\\?\C:\x` → `C:\x`, `\\?\UNC\server\x` → `\\server\x`.
fn without_verbatim(p: &Path) -> PathBuf {
    let Some(s) = p.to_str() else { return p.to_path_buf() };
    if let Some(r) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{r}"));
    }
    match s.strip_prefix(r"\\?\") {
        Some(r) if r.as_bytes().get(1) == Some(&b':') => PathBuf::from(r),
        _ => p.to_path_buf(),
    }
}

/// A finished file under another name next to where it goes, so that one
/// that's cut short never has the real name.
fn write_part(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    use std::io::Write;
    static N: AtomicU64 = AtomicU64::new(0);
    let part = dir.join(format!(".{name}.{}-{}.part", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&part)?;
    let r = f.write_all(bytes).and_then(|_| f.sync_all());
    drop(f);
    if let Err(e) = r {
        let _ = fs::remove_file(&part);
        return Err(e.into());
    }
    Ok(part)
}

/// A new file called `name`, or "name (2)" if that's taken.
pub fn write_new(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let part = write_part(dir, name, bytes)?;
    for _ in 0..50 {
        let to = unique_name(dir, name);
        match rename_new(&part, &to) {
            Ok(()) => return Ok(to),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                let _ = fs::remove_file(&part);
                return Err(e.into());
            }
        }
    }
    let _ = fs::remove_file(&part);
    bail!("no free name for {name}")
}

/// New contents for a file. The old file goes to the Recycle Bin; where
/// there is none, nothing is changed.
pub fn write_over(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().ok_or_else(|| anyhow::anyhow!("no folder"))?;
    if !bin::available(dir) {
        bail!("this drive has no Recycle Bin to keep the old one in. Save a copy instead");
    }
    if fs::symlink_metadata(path)?.is_symlink() {
        bail!("this is a link to a file somewhere else. Save a copy instead");
    }
    let part = write_part(dir, &display_name(path), bytes)?;
    if let Err(e) = bin::delete(path) {
        let _ = fs::remove_file(&part);
        return Err(e);
    }
    // Something may be looking at the new file for a moment (a virus scanner).
    let mut r = put_in_place(&part, path);
    for _ in 0..8 {
        if r.as_ref().map_or_else(|e| e.kind() == io::ErrorKind::AlreadyExists, |_| true) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        r = put_in_place(&part, path);
    }
    let Err(e) = r else { return Ok(()) };
    if restore_from_trash(&[path.to_path_buf()]).is_ok() {
        let _ = fs::remove_file(&part);
        bail!("the new one couldn't take its place, so the old one was put back ({e})");
    }
    bail!("the new one couldn't take its place. The old one is in the Recycle Bin, and the new one is {} ({e})", part.display())
}

/// Rename that never replaces something already at `to` (`fs::rename` would).
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    if present(to) {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} already exists", to.display())));
    }
    fs::rename(from, to)
}

/// The last step of a Replace: the new item takes the name.
fn put_in_place(stage: &Path, target: &Path) -> io::Result<()> {
    #[cfg(test)]
    if display_name(target).contains("norename") {
        return Err(io::Error::other("test: the rename fails"));
    }
    rename_new(stage, target)
}

/// An unused name in `dir` for trees' own temporary items.
fn free_name(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !present(&first) {
        return first;
    }
    (2..).map(|n| dir.join(format!("{name}-{n}"))).find(|p| !present(p)).expect("unbounded")
}

fn transfer(p: &Progress, kind: OpKind, src: &Path, dest_dir: &Path) -> Result<()> {
    let name = src.file_name().context("no file name")?;
    let meta = fs::symlink_metadata(src)?;
    let (src_dir, src_link) = (meta.is_dir(), meta.is_symlink());
    // Also when one of the two paths goes through a junction.
    let same_place = src.parent().is_some_and(|d| d == dest_dir || matches!((fs::canonicalize(d), fs::canonicalize(dest_dir)), (Ok(a), Ok(b)) if a == b));
    if kind == OpKind::Move && same_place {
        return Ok(()); // moving onto itself: nothing to do
    }
    if src_dir && is_within(dest_dir, src) {
        bail!("the destination folder is inside the folder being {}", if kind == OpKind::Move { "moved" } else { "copied" });
    }
    let mut target = dest_dir.join(name);
    if present(&target) {
        let target_dir = target.is_dir();
        // Only a file (or link) over a file (or link) replaces anything.
        let replaces = !src_dir && (!target_dir || (src_link && !real_dir(&target)));
        let no_bin = replaces && !bin::available(dest_dir);
        let choice = if same_place { Conflict::KeepBoth } else { p.resolve(src, &target, no_bin) };
        match choice {
            Conflict::Skip => {
                p.done_bytes.fetch_add(tree_size(src), Ordering::Relaxed);
                return Ok(());
            }
            Conflict::KeepBoth => target = unique_name(dest_dir, &name.to_string_lossy()),
            Conflict::Replace | Conflict::ReplacePermanently => {
                if src_dir && target_dir {
                    // Merge folders, as Explorer does: recurse with the same rules.
                    return merge_dir(p, kind, src, &target);
                }
                if !replaces {
                    // Explorer refuses this too: a file must never wipe out a
                    // whole folder tree (or the other way round).
                    bail!(
                        "can't replace a {} with a {} of the same name; rename one of them first",
                        if target_dir { "folder" } else { "file" },
                        if src_dir { "folder" } else if src_link { "link" } else { "file" }
                    );
                }
                if no_bin && choice != Conflict::ReplacePermanently {
                    bail!("the Recycle Bin can't take the existing item, so it was left as it was");
                }
                return replace(p, kind, src, dest_dir, &target, no_bin);
            }
        }
    }
    *p.current.lock().unwrap() = display_name(src);
    if kind == OpKind::Move && rename_new(src, &target).is_ok() {
        p.done_bytes.fetch_add(tree_size(&target), Ordering::Relaxed);
        p.finished_item(src, &target, false);
        return Ok(());
    }
    // Copy (or a move across drives: copy, then remove the originals).
    let log = copy_new(p, src, &target)?;
    if p.cancelled() {
        // Don't leave a half-copied file looking finished.
        remove_staged(&target);
        return Ok(());
    }
    if kind == OpKind::Move {
        remove_originals(p, &log);
    }
    p.skipped.lock().unwrap().extend(log.skipped);
    p.finished_item(src, &target, false);
    Ok(())
}

/// Is this a folder, or a link that's removed like one (a junction)?
fn removed_as_dir(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        m.is_dir() || m.file_type().is_symlink_dir()
    }
    #[cfg(not(windows))]
    m.is_dir()
}

/// Remove one file, link (never what it points to) or empty folder, also
/// when it's marked read-only.
fn remove_one(path: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(path)?;
    let go = || if removed_as_dir(&m) { fs::remove_dir(path) } else { fs::remove_file(path) };
    let r = go();
    #[cfg(windows)]
    if r.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied) && m.permissions().readonly() && !m.is_symlink() {
        let mut writable = m.permissions();
        #[allow(clippy::permissions_set_readonly_false)] // Windows: just the attribute
        writable.set_readonly(false);
        fs::set_permissions(path, writable)?;
        let r = go();
        if r.is_err() {
            let _ = fs::set_permissions(path, m.permissions());
        }
        return r;
    }
    r
}

/// Remove a staging copy trees made itself (never a user's item).
fn remove_staged(path: &Path) {
    let _ = if real_dir(path) { fs::remove_dir_all(path) } else { remove_one(path) };
}

/// Take a staged Replace back: the original returns to its place (or the
/// staged copy goes). Returns a note for the error message if it couldn't.
fn unstage(stage: &Path, src: &Path, renamed: bool) -> String {
    if !renamed {
        remove_staged(stage);
    } else if rename_new(stage, src).is_err() {
        return format!("; the new one is at {}", stage.display());
    }
    String::new()
}

fn is_link_to(src: &Path, target: &Path) -> bool {
    // (Two links to the same place may replace each other.)
    let link = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_symlink());
    link(src) && !link(target) && matches!((fs::canonicalize(src), fs::canonicalize(target)), (Ok(a), Ok(b)) if a == b)
}

/// "Replace" on a clash: put the new item next to the old one under a
/// staging name first, then send the old one to the Recycle Bin, then rename
/// the new one into place. If a step fails, everything goes back the way it
/// was; if even that fails, the old item is in the bin and undo has it.
///
/// `permanent` (no Recycle Bin there, and the user chose it): the old item
/// is renamed aside instead, and deleted only once the new one is in place.
fn replace(p: &Progress, kind: OpKind, src: &Path, dest_dir: &Path, target: &Path, mut permanent: bool) -> Result<()> {
    // A link to the very item it would replace: the file would be gone and
    // the link left pointing at itself.
    if is_link_to(src, target) {
        bail!("{} is a link to the item it would replace", display_name(src));
    }
    let name = target.file_name().context("no file name")?.to_string_lossy().into_owned();
    let stage = free_name(dest_dir, &format!(".{name}.trees-replace"));
    *p.current.lock().unwrap() = display_name(src);
    let renamed = kind == OpKind::Move && rename_new(src, &stage).is_ok();
    let log = if renamed { CopyLog::default() } else { copy_new(p, src, &stage)? };
    if !renamed && p.cancelled() {
        remove_staged(&stage);
        return Ok(());
    }
    // The new item is at `at`: count it, and finish a move across drives.
    let arrived = |at: &Path| {
        if renamed {
            p.done_bytes.fetch_add(tree_size(at), Ordering::Relaxed);
        } else if kind == OpKind::Move {
            remove_originals(p, &log);
        }
    };
    if !permanent {
        p.pin_replaced(target);
        match bin::delete(target) {
            Ok(()) => {
                if let Err(e) = put_in_place(&stage, target) {
                    let back = restore_from_trash(&[target.to_path_buf()]);
                    let note = unstage(&stage, src, renamed);
                    if back.is_ok() {
                        bail!("the new {name} couldn't take the old one's place, so the old one was put back{note} ({e})");
                    }
                    p.add_step(src, target, false, true);
                    bail!("the new {name} couldn't take the old one's place; the old one is in the Recycle Bin, and Undo brings it back{note} ({e})");
                }
                arrived(target);
                p.finished_item(src, target, true);
                return Ok(());
            }
            // The bin won't take it (too big, say). The copy is made, so ask
            // now; nothing is deleted for good without that answer.
            Err(e) if bin::refused(&e) => match p.resolve(src, target, true) {
                Conflict::ReplacePermanently => permanent = true,
                Conflict::KeepBoth => {
                    let other = unique_name(dest_dir, &name);
                    if let Err(e) = rename_new(&stage, &other) {
                        let note = unstage(&stage, src, renamed);
                        bail!("couldn't keep both{note} ({e})");
                    }
                    arrived(&other);
                    p.finished_item(src, &other, false);
                    return Ok(());
                }
                c => {
                    let note = unstage(&stage, src, renamed);
                    if c == Conflict::Skip && note.is_empty() {
                        return Ok(());
                    }
                    bail!("the Recycle Bin can't take the existing {name}, so it was left as it was{note}");
                }
            },
            Err(e) => {
                let note = unstage(&stage, src, renamed);
                bail!("couldn't move the existing {name} to the Recycle Bin, so it was left as it was{note} ({e})");
            }
        }
    }
    debug_assert!(permanent);
    let aside = free_name(dest_dir, &format!(".{name}.trees-old"));
    if let Err(e) = rename_new(target, &aside) {
        let note = unstage(&stage, src, renamed);
        bail!("couldn't replace the existing {name}, so it was left as it was{note} ({e})");
    }
    if let Err(e) = put_in_place(&stage, target) {
        let back = rename_new(&aside, target);
        let note = unstage(&stage, src, renamed);
        match back {
            Ok(()) => bail!("the new {name} couldn't take the old one's place, so the old one was put back{note} ({e})"),
            Err(_) => bail!("the new {name} couldn't take the old one's place; the old one is at {}{note} ({e})", aside.display()),
        }
    }
    arrived(target);
    // In `done` (it's selected afterwards) but not a step: there's no undo.
    p.done.lock().unwrap().push((src.to_path_buf(), target.to_path_buf()));
    p.replaced_for_good.fetch_add(1, Ordering::Relaxed);
    if let Err(e) = remove_one(&aside) {
        bail!("replaced, but the old version couldn't be deleted; it's at {} ({e})", aside.display());
    }
    Ok(())
}

fn merge_dir(p: &Progress, kind: OpKind, src: &Path, target: &Path) -> Result<()> {
    if is_within(target, src) {
        bail!("the destination folder leads back into the folder being {}", if kind == OpKind::Move { "moved" } else { "copied" });
    }
    for e in fs::read_dir(src)? {
        if p.cancelled() {
            break;
        }
        match e {
            Ok(e) => {
                if let Err(err) = transfer(p, kind, &e.path(), target) {
                    p.skip(e.path(), format!("{err:#}"));
                }
            }
            Err(err) => {
                p.skip(src.to_path_buf(), format!("couldn't list everything in it: {err}"));
                break;
            }
        }
    }
    if kind == OpKind::Move {
        let _ = remove_one(src); // only if it's now empty
    }
    // Not a step for undo: the folder was there before. Undo handles what
    // went into it item by item and never takes the whole folder away.
    p.merged.lock().unwrap().push(src.to_path_buf());
    p.done.lock().unwrap().push((src.to_path_buf(), target.to_path_buf()));
    Ok(())
}

/// What a copy did, item by item.
#[derive(Default)]
struct CopyLog {
    /// Everything copied, contents before their folder.
    copied: Vec<Copied>,
    /// Items inside that couldn't be copied, and why.
    skipped: Vec<(PathBuf, String)>,
}

struct Copied {
    src: PathBuf,
    /// Size and date of a file when it was copied.
    stamp: Option<(u64, Option<std::time::SystemTime>)>,
}

/// Finish a move by copying: remove exactly the originals that were copied.
/// Whatever was skipped, changed since, or turned up since stays, and so do
/// the folders it's in.
fn remove_originals(p: &Progress, log: &CopyLog) {
    for c in &log.copied {
        let why = match (&c.stamp, fs::symlink_metadata(&c.src)) {
            (_, Err(e)) if e.kind() == io::ErrorKind::NotFound => continue,
            (Some(s), Ok(m)) if (m.len(), m.modified().ok()) != *s => "it changed while it was being moved".to_string(),
            _ => match remove_one(&c.src) {
                Ok(()) => continue,
                // A folder that still has something in it: that was reported.
                Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => continue,
                Err(e) => e.to_string(),
            },
        };
        p.kept.lock().unwrap().push((c.src.clone(), why));
    }
}

/// Copies `src` to a new `dst` (nothing may be there yet). Every folder and
/// file is created new, never into or over something already there. Items
/// inside a folder that can't be copied are skipped and listed in the log;
/// `Err` means nothing was copied and nothing is left at `dst`. A single
/// file is copied whole or not at all (review D2).
fn copy_new(p: &Progress, src: &Path, dst: &Path) -> Result<CopyLog> {
    let mut log = CopyLog::default();
    copy_item(p, src, dst, (src, dst), &mut log)?;
    Ok(log)
}

/// Errors that every further item would hit too: stop, don't skip.
fn is_disk_full(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<io::Error>().is_some_and(|e| matches!(e.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded)))
}

/// The recursive part of `copy_new`; `roots` are its source and destination.
fn copy_item(p: &Progress, src: &Path, dst: &Path, roots: (&Path, &Path), log: &mut CopyLog) -> Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let mark = (log.copied.len(), log.skipped.len());
    let mut stamp = None;
    if meta.is_symlink() {
        // Links and junctions are made again, never followed: no loops, and
        // no copying of whole folders from somewhere else.
        *p.current.lock().unwrap() = display_name(src);
        if let Err(e) = copy_link(src, dst, roots) {
            // Windows may not allow making file links: a copy then gets the
            // file itself. (A move leaves the link where it is.)
            match fs::metadata(src) {
                Ok(m) if m.is_file() && p.kind == OpKind::Copy && !present(dst) => {
                    copy_file(p, src, dst, &m)?;
                }
                _ => return Err(e.context("couldn't make the link again")),
            }
        }
    } else if meta.is_dir() {
        // Fails if anything is at `dst` (then there's nothing of ours to clean).
        fs::create_dir(dst).with_context(|| format!("can't create {}", dst.display()))?;
        let entries = match fs::read_dir(src) {
            Ok(rd) => rd,
            Err(e) => {
                remove_staged(dst);
                return Err(e.into());
            }
        };
        for e in entries {
            if p.cancelled() {
                return Ok(());
            }
            let e = match e {
                Ok(e) => e,
                Err(e) => {
                    log.skipped.push((src.to_path_buf(), format!("couldn't list everything in it: {e}")));
                    break;
                }
            };
            let before = p.done_bytes.load(Ordering::Relaxed);
            if let Err(err) = copy_item(p, &e.path(), &dst.join(e.file_name()), roots, log) {
                if is_disk_full(&err) || !present(dst) {
                    // Nothing in here is copied after all: a move must not
                    // take any of it for done.
                    log.copied.truncate(mark.0);
                    log.skipped.truncate(mark.1);
                    remove_staged(dst);
                    return Err(err);
                }
                p.done_bytes.store(before + tree_size(&e.path()), Ordering::Relaxed);
                log.skipped.push((e.path(), format!("{err:#}")));
            }
        }
    } else {
        if !copy_file(p, src, dst, &meta)? {
            return Ok(()); // cancelled
        }
        stamp = Some((meta.len(), meta.modified().ok()));
    }
    log.copied.push(Copied { src: src.to_path_buf(), stamp });
    Ok(())
}

/// Make the link or junction `src` again at `dst`. One that points inside
/// the copied tree points to the same place inside the copy.
fn copy_link(src: &Path, dst: &Path, roots: (&Path, &Path)) -> Result<()> {
    let mut to = without_verbatim(&fs::read_link(src)?);
    if let Ok(rest) = to.strip_prefix(roots.0) {
        to = if rest.as_os_str().is_empty() { roots.1.to_path_buf() } else { roots.1.join(rest) };
    }
    if present(dst) {
        bail!("{} already exists", dst.display());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{symlink_dir, symlink_file, FileTypeExt};
        if !fs::symlink_metadata(src)?.file_type().is_symlink_dir() {
            symlink_file(&to, dst)?;
        } else if to.to_str().is_some_and(|s| s.as_bytes().get(1..3) == Some(b":\\")) {
            // A folder on a drive: a junction, which needs no special rights.
            make_junction(dst, &to)?;
        } else {
            symlink_dir(&to, dst)?;
        }
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&to, dst)?;
    Ok(())
}

/// Make the folder `at` a junction to `to` (a full `C:\...` path).
#[cfg(windows)]
fn make_junction(at: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            device: *mut std::ffi::c_void,
            code: u32,
            input: *const std::ffi::c_void,
            input_len: u32,
            output: *mut std::ffi::c_void,
            output_len: u32,
            returned: *mut u32,
            overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;

    let to: PathBuf = to.components().collect(); // only `\` works in there
    let print: Vec<u16> = to.as_os_str().encode_wide().collect();
    let subst: Vec<u16> = r"\??\".encode_utf16().chain(print.iter().copied()).collect();
    // REPARSE_DATA_BUFFER for a mount point: header, four name offsets and
    // lengths (in bytes), then both names with their zeros.
    let (sl, pl) = (subst.len() * 2, print.len() * 2);
    let data_len = 8 + sl + 2 + pl + 2;
    if data_len + 8 > 16 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the link's target path is too long"));
    }
    let mut buf: Vec<u8> = Vec::with_capacity(data_len + 8);
    buf.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    for n in [data_len, 0, 0, sl, sl + 2, pl] {
        buf.extend((n as u16).to_le_bytes());
    }
    for w in subst.iter().chain(&[0]).chain(&print).chain(&[0]) {
        buf.extend(w.to_le_bytes());
    }
    fs::create_dir(at)?;
    let set = || -> io::Result<()> {
        let dir = fs::OpenOptions::new().write(true).custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS).open(at)?;
        let mut returned = 0u32;
        // SAFETY: `dir` is an open handle, `buf` is valid for its length, and
        // there's no output buffer or overlapped call.
        let ok = unsafe {
            DeviceIoControl(dir.as_raw_handle() as *mut _, FSCTL_SET_REPARSE_POINT, buf.as_ptr() as *const _, buf.len() as u32, std::ptr::null_mut(), 0, &mut returned, std::ptr::null_mut())
        };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    };
    let r = set();
    if r.is_err() {
        let _ = fs::remove_dir(at); // still the empty folder made above
    }
    r
}

/// Chunked copy so progress moves and cancel works inside big files. The
/// copy is created new (a file that appeared at `dst` since the check is
/// never truncated), and a copy that fails halfway is removed, not left
/// under the real name looking finished (review D2). `false`: cancelled.
fn copy_file(p: &Progress, src: &Path, dst: &Path, meta: &fs::Metadata) -> Result<bool> {
    *p.current.lock().unwrap() = display_name(src);
    let mut from = fs::File::open(src)?;
    let mut to = fs::OpenOptions::new().write(true).create_new(true).open(dst).with_context(|| format!("can't create {}", dst.display()))?;
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    let copied = (|| -> Result<bool> {
        loop {
            if p.cancelled() {
                return Ok(false);
            }
            let n = from.read(&mut buf)?;
            if n == 0 {
                // The end came early (a share dropping out)?
                if total < meta.len() {
                    bail!("only part of {} could be read", display_name(src));
                }
                // A move deletes the original next: have the copy on the disk
                // first, not only in memory (a drive pulled right after
                // "Moved"). Tiny files skip the wait, there can be thousands.
                if p.kind == OpKind::Move && total >= SYNC_FROM {
                    match to.sync_all() {
                        Err(e) if !cant_sync(&e) => return Err(e.into()),
                        _ => {}
                    }
                }
                if to.metadata()?.len() != total {
                    bail!("the copy came out incomplete");
                }
                return Ok(true);
            }
            to.write_all(&buf[..n])?;
            total += n as u64;
            p.done_bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
    })();
    if !matches!(copied, Ok(true)) {
        drop(to);
        let _ = fs::remove_file(dst); // ours: created new above
        return copied;
    }
    keep_origin(src, dst);
    // Keep the original's dates and read-only flag, as Explorer does.
    if let Ok(m) = meta.modified() {
        let _ = to.set_modified(m);
    }
    drop(to);
    keep_attributes(dst, meta);
    Ok(true)
}

/// "This came from the internet" goes along with the file, so Windows still
/// warns before running the copy. Drives that can't hold the mark go without.
#[cfg(windows)]
fn keep_origin(src: &Path, dst: &Path) {
    let mark = |p: &Path| {
        let mut s = any_length(p).into_os_string();
        s.push(":Zone.Identifier");
        s
    };
    let mut text = Vec::new();
    let read = fs::File::open(mark(src)).and_then(|f| f.take(64 * 1024).read_to_end(&mut text));
    if read.is_ok() && !text.is_empty() {
        let _ = fs::write(mark(dst), text);
    }
}

#[cfg(not(windows))]
fn keep_origin(_src: &Path, _dst: &Path) {}

/// From this size a moved file is flushed to disk before its original goes.
const SYNC_FROM: u64 = 64 * 1024;

/// The drive has no way to flush (some virtual and redirected ones), as
/// opposed to a flush that went wrong.
fn cant_sync(e: &io::Error) -> bool {
    // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_CALL_NOT_IMPLEMENTED
    e.kind() == io::ErrorKind::Unsupported || cfg!(windows) && matches!(e.raw_os_error(), Some(1 | 50 | 120))
}

/// `p` in the form Windows takes at any length (`\\?\...`), if it's long.
#[cfg(windows)]
fn any_length(p: &Path) -> PathBuf {
    let Ok(abs) = std::path::absolute(p) else { return p.to_path_buf() };
    let Some(s) = abs.to_str() else { return p.to_path_buf() };
    if s.len() < 240 || s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
        p.to_path_buf()
    } else if let Some(share) = s.strip_prefix(r"\\") {
        PathBuf::from(format!(r"\\?\UNC\{share}"))
    } else {
        PathBuf::from(format!(r"\\?\{s}"))
    }
}

/// Read-only, hidden and system carry over. Not the marks that belong to
/// where the original lives: a full copy of an online-only file isn't
/// "offline".
#[cfg(windows)]
fn keep_attributes(dst: &Path, meta: &fs::Metadata) {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_FLAGS_AND_ATTRIBUTES};
    const ARCHIVE: u32 = 0x20;
    const NORMAL: u32 = 0x80;
    let keep = meta.file_attributes() & (0x1 | 0x2 | 0x4 | ARCHIVE);
    // SAFETY: the HSTRING outlives the call.
    let _ = unsafe { SetFileAttributesW(&windows::core::HSTRING::from(any_length(dst).as_path()), FILE_FLAGS_AND_ATTRIBUTES(if keep == 0 { NORMAL } else { keep })) };
}

#[cfg(not(windows))]
fn keep_attributes(dst: &Path, meta: &fs::Metadata) {
    let _ = fs::set_permissions(dst, meta.permissions());
}

/// Whether deleting something in `dir` can go to a Recycle Bin: not on
/// network drives, not on removable ones without a bin, and not where
/// "don't move files to the Recycle Bin" is set. When unsure it says yes:
/// the bin then refuses and the user is asked.
#[cfg(windows)]
fn has_recycle_bin(dir: &Path) -> bool {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW};
    use windows::Win32::System::Registry::{RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};
    const REMOVABLE: u32 = 2;
    const REMOTE: u32 = 4;
    let text = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]);
    // The real folder: a junction may lead to another drive.
    let real = without_verbatim(&fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()));
    let mut buf = vec![0u16; 32 * 1024];
    if unsafe { GetVolumePathNameW(&HSTRING::from(real.as_os_str()), &mut buf) }.is_err() {
        return true;
    }
    let root = text(&buf);
    match unsafe { GetDriveTypeW(&HSTRING::from(&root)) } {
        REMOTE => return false,
        REMOVABLE if !Path::new(&root).join("$RECYCLE.BIN").is_dir() => return false,
        _ => {}
    }
    let is_set = |hive: HKEY, key: &str, value: &str| {
        let (mut v, mut size) = (0u32, 4u32);
        let r = unsafe { RegGetValueW(hive, &HSTRING::from(key), &HSTRING::from(value), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as *mut _), Some(&mut size)) };
        r == ERROR_SUCCESS && v != 0
    };
    const POLICY: &str = r"Software\Microsoft\Windows\CurrentVersion\Policies\Explorer";
    if is_set(HKEY_CURRENT_USER, POLICY, "NoRecycleFiles") || is_set(HKEY_LOCAL_MACHINE, POLICY, "NoRecycleFiles") {
        return false;
    }
    // Per drive: \\?\Volume{guid}\ → BitBucket\Volume\{guid}.
    let mut vol = [0u16; 64];
    if unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(HSTRING::from(&root).as_ptr()), &mut vol) }.is_ok() {
        let vol = text(&vol);
        if let (Some(a), Some(b)) = (vol.find('{'), vol.find('}')) {
            let key = format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{}", &vol[a..=b]);
            return !is_set(HKEY_CURRENT_USER, &key, "NukeOnDelete");
        }
    }
    true
}

#[cfg(not(windows))]
#[cfg_attr(test, allow(dead_code))]
fn has_recycle_bin(_dir: &Path) -> bool {
    true
}

// ---------------------------------------------------------------- undo

/// One item a copy or move put somewhere.
#[derive(Clone, Debug)]
pub struct Step {
    from: PathBuf,
    to: PathBuf,
    /// The new item is at `to` (not when only the old one got moved away).
    arrived: bool,
    /// What was at `to` before is in the Recycle Bin...
    replaced: bool,
    /// ...as this entry; `None`: the newest one for `to`.
    pick: Option<bin::Pick>,
}

#[derive(Clone, Debug)]
pub enum Undo {
    Renamed { from: PathBuf, to: PathBuf },
    /// A copy or move: take the new items away again (or back to where they
    /// came from), and bring what they replaced back from the Recycle Bin.
    /// `kept`: originals of a move that are still in place.
    Transferred { moved: bool, steps: Vec<Step>, kept: Vec<PathBuf> },
    Created(PathBuf),
    Recycled(Vec<PathBuf>),
}

impl Undo {
    pub fn label(&self) -> String {
        match self {
            Undo::Renamed { to, .. } => format!("Undo rename of {}", display_name(to)),
            Undo::Transferred { moved, steps, .. } => {
                let n = steps.iter().filter(|s| s.arrived).count();
                let old = steps.iter().filter(|s| s.replaced).count();
                let what = format!("Undo {} of {n} item{}", if *moved { "move" } else { "copy" }, plural(n));
                match (n, old) {
                    (_, 0) => what,
                    (0, _) => format!("Bring back {old} replaced item{}", plural(old)),
                    _ => format!("{what} (and bring back {old} replaced item{})", plural(old)),
                }
            }
            Undo::Created(p) => format!("Undo new {}", display_name(p)),
            Undo::Recycled(v) => format!("Restore {} item{} from the Recycle Bin", v.len(), plural(v.len())),
        }
    }

    pub fn paths(&self) -> Vec<&Path> {
        match self {
            Undo::Renamed { from, to } => vec![from, to],
            Undo::Transferred { steps, .. } => steps.iter().flat_map(|s| [s.from.as_path(), s.to.as_path()]).collect(),
            Undo::Created(p) => vec![p],
            Undo::Recycled(v) => v.iter().map(PathBuf::as_path).collect(),
        }
    }

    /// Whether the other change was to some of the same items, or to
    /// something inside or around them. The earlier of the two then can't be
    /// undone first: its paths may name something else by now.
    pub fn meets(&self, other: &Undo) -> bool {
        let inside = |a: &Undo, b: &Undo| {
            let around: HashSet<String> = b.paths().into_iter().map(path_key).collect();
            a.paths().into_iter().any(|p| p.ancestors().any(|x| around.contains(&path_key(x))))
        };
        inside(self, other) || inside(other, self)
    }

    /// The undo entry for a finished job, if it can be undone.
    pub fn for_job(p: &Progress) -> Option<Undo> {
        match p.kind {
            OpKind::Copy | OpKind::Move => {
                let steps = p.steps.lock().unwrap().clone();
                let kept = p.kept.lock().unwrap().iter().map(|(s, _)| s.clone()).collect();
                (!steps.is_empty()).then_some(Undo::Transferred { moved: p.kind == OpKind::Move, steps, kept })
            }
            OpKind::Recycle => {
                let done: Vec<_> = p.done.lock().unwrap().iter().map(|(s, _)| s.clone()).collect();
                (!done.is_empty()).then_some(Undo::Recycled(done))
            }
            OpKind::Delete | OpKind::Undo => None,
        }
    }

    /// What there still is to undo after `apply` failed, if trying again
    /// makes sense (a file that was in use, a drive that was away).
    fn left(self) -> Option<Undo> {
        match self {
            Undo::Renamed { from, to } => present(&to).then_some(Undo::Renamed { from, to }),
            Undo::Created(p) => present(&p).then_some(Undo::Created(p)),
            Undo::Recycled(v) => {
                let v: Vec<PathBuf> = v.into_iter().filter(|p| !present(p)).collect();
                (!v.is_empty()).then_some(Undo::Recycled(v))
            }
            // Partly undone: starting over could take it further apart.
            Undo::Transferred { .. } => None,
        }
    }

    /// Undo as much as possible: one item that can't go back doesn't stop
    /// the rest. The error lists what couldn't.
    #[cfg(test)]
    pub fn apply(self) -> Result<()> {
        self.apply_noting(&mut Vec::new())
    }

    /// `back` gets what was really moved back: (from, to).
    fn apply_noting(self, back: &mut Vec<(PathBuf, PathBuf)>) -> Result<()> {
        match self {
            Undo::Renamed { from, to } => {
                // "Photo" back to "photo" is the same file, not another one.
                if present(&from) && !same_but_case(&to, &from) {
                    bail!("{} exists again", from.display());
                }
                fs::rename(&to, &from)?;
                back.push((to, from));
            }
            Undo::Transferred { moved, steps, kept } => undo_transfer(moved, steps, &kept, back)?,
            Undo::Created(p) => bin::delete(&p)?,
            Undo::Recycled(paths) => restore_from_trash(&paths)?,
        }
        Ok(())
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// `Ok` if nothing went wrong, else one error naming the first few.
fn sum_up(problems: Vec<String>) -> Result<()> {
    match problems.len() {
        0 => Ok(()),
        1 => bail!("{}", problems[0]),
        n => {
            let more = if n > 5 { format!("\nand {} more", n - 5) } else { String::new() };
            bail!("{n} problems (the rest was undone):\n{}{more}", problems[..n.min(5)].join("\n"))
        }
    }
}

fn undo_transfer(moved: bool, mut steps: Vec<Step>, kept: &[PathBuf], back: &mut Vec<(PathBuf, PathBuf)>) -> Result<()> {
    // Find the old items in the Recycle Bin first: undoing a copy recycles
    // the new items under the same paths, and those must not come back.
    let open: Vec<usize> = (0..steps.len()).filter(|&i| steps[i].replaced && steps[i].pick.is_none()).collect();
    if !open.is_empty() {
        let paths: Vec<PathBuf> = open.iter().map(|&i| steps[i].to.clone()).collect();
        for (i, pick) in open.into_iter().zip(bin::picks(&paths)?) {
            steps[i].pick = pick;
        }
    }
    let kept: HashSet<String> = kept.iter().map(|k| path_key(k)).collect();
    let mut problems = Vec::new();
    // Go back in rounds, latest first. Within a round no step touches a
    // target of (or inside) an earlier one, so all its new items can go
    // before all its old ones return, which keeps shell calls few.
    let mut rounds: Vec<Vec<Step>> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for s in steps {
        if rounds.is_empty() || s.to.ancestors().any(|a| seen.contains(&path_key(a))) {
            rounds.push(Vec::new());
            seen.clear();
        }
        seen.insert(path_key(&s.to));
        rounds.last_mut().unwrap().push(s);
    }
    for round in rounds.into_iter().rev() {
        let arrived = round.iter().rev().filter(|s| s.arrived);
        if moved {
            for s in arrived {
                put_back(&s.to, &s.from, s.replaced, &kept, &mut problems, back);
            }
        } else {
            // Undoing a copy recycles the copies rather than deleting them.
            let copies: Vec<&PathBuf> = arrived.map(|s| &s.to).filter(|t| present(t)).collect();
            if !copies.is_empty() && bin::delete_all(&copies).is_err() {
                // One by one, so that one failure doesn't stop the rest.
                for c in copies.into_iter().filter(|c| present(c)) {
                    if let Err(e) = bin::delete(c) {
                        problems.push(format!("{} couldn't go to the Recycle Bin ({e})", display_name(c)));
                    }
                }
            }
        }
        let mut picks = Vec::new();
        for s in round.into_iter().filter(|s| s.replaced) {
            match s.pick {
                Some(p) => picks.push(p),
                None => problems.push(format!("the old {} isn't in the Recycle Bin anymore", display_name(&s.to))),
            }
        }
        restore_checked(picks, &mut problems);
    }
    sum_up(problems)
}

/// Undo one moved item: `now` goes back to `orig`. `vacate`: something else
/// is waiting for the name `now` has, so it must leave.
fn put_back(now: &Path, orig: &Path, vacate: bool, kept: &HashSet<String>, problems: &mut Vec<String>, back: &mut Vec<(PathBuf, PathBuf)>) {
    let name = display_name(now);
    if !present(now) {
        problems.push(format!("{name} isn't there anymore"));
    } else if !present(orig) {
        // A merge may have removed the (emptied) source folder.
        if let Some(parent) = orig.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if move_back(now, orig, problems) {
            back.push((now.to_path_buf(), orig.to_path_buf()));
        }
    } else if real_dir(now) && real_dir(orig) {
        // Part of the folder never left: put the rest back into it.
        match fs::read_dir(now) {
            Ok(rd) => {
                for e in rd.flatten() {
                    put_back(&e.path(), &orig.join(e.file_name()), false, kept, problems, back);
                }
                if fs::remove_dir(now).is_ok() {
                    back.push((now.to_path_buf(), orig.to_path_buf())); // it was empty by now
                }
            }
            Err(e) => problems.push(format!("{name}: {e}")),
        }
    } else if kept.contains(&path_key(orig)) {
        // The original couldn't be removed, so this one is an extra copy.
        if let Err(e) = bin::delete(now) {
            problems.push(format!("{name} couldn't go to the Recycle Bin ({e})"));
        }
    } else if let (true, Some(dir)) = (vacate, orig.parent()) {
        let other = unique_name(dir, &display_name(orig));
        if move_back(now, &other, problems) {
            back.push((now.to_path_buf(), other.clone()));
            problems.push(format!("{} exists again, so the moved one went back as {}", orig.display(), display_name(&other)));
        }
    } else {
        problems.push(format!("{} exists again, so the moved one stayed at {}", orig.display(), now.display()));
    }
}

/// Move `now` to the free path `orig`, by copying if it's on another drive.
fn move_back(now: &Path, orig: &Path, problems: &mut Vec<String>) -> bool {
    if rename_new(now, orig).is_ok() {
        return true;
    }
    let p = Progress::new(OpKind::Move);
    match copy_new(&p, now, orig) {
        Ok(log) => {
            remove_originals(&p, &log);
            let kept = p.kept.lock().unwrap();
            problems.extend(log.skipped.iter().chain(kept.iter()).map(|(f, why)| format!("{} ({why})", f.display())));
            true
        }
        Err(e) => {
            problems.push(format!("{}: {e:#}", now.display()));
            false
        }
    }
}

/// Bring items back from the Recycle Bin, never over something that took
/// their place, and check that they arrived.
fn restore_checked(picks: Vec<bin::Pick>, problems: &mut Vec<String>) {
    let (taken, free): (Vec<_>, Vec<_>) = picks.into_iter().partition(|p| present(&bin::orig(p)));
    problems.extend(taken.iter().map(|p| format!("{} exists again, so the old one stayed in the Recycle Bin", bin::orig(p).display())));
    if free.is_empty() {
        return;
    }
    let paths: Vec<PathBuf> = free.iter().map(bin::orig).collect();
    for dir in paths.iter().filter_map(|p| p.parent()) {
        let _ = fs::create_dir_all(dir);
    }
    let why = match bin::restore(free) {
        Ok(()) => String::new(),
        Err(e) => format!(" ({e})"),
    };
    problems.extend(paths.iter().filter(|p| !present(p)).map(|p| format!("{} couldn't be restored from the Recycle Bin{why}", p.display())));
}

fn restore_from_trash(paths: &[PathBuf]) -> Result<()> {
    let found = bin::picks(paths)?;
    if found.iter().all(Option::is_none) {
        bail!("those items aren't in the Recycle Bin anymore");
    }
    let mut problems: Vec<String> = paths.iter().zip(&found).filter(|(_, f)| f.is_none()).map(|(p, _)| format!("{} isn't in the Recycle Bin anymore", display_name(p))).collect();
    restore_checked(found.into_iter().flatten().collect(), &mut problems);
    sum_up(problems)
}

/// The Recycle Bin, as file operations and undo use it. Tests get a
/// stand-in folder instead, so running them never fills the real Recycle
/// Bin with test files (or restores something of the user's).
mod bin {
    use super::*;

    #[cfg(not(test))]
    pub use real::*;
    #[cfg(test)]
    pub use fake::*;

    #[cfg(not(test))]
    mod real {
        use super::*;

        pub type Pick = super::super::TrashPick;

        pub fn delete_all<P: AsRef<Path>>(paths: impl IntoIterator<Item = P>) -> Result<()> {
            trash::delete_all(paths).map_err(in_words)?;
            Ok(())
        }

        pub fn delete(path: &Path) -> Result<()> {
            trash::delete(path).map_err(in_words)?;
            Ok(())
        }

        /// The newest entry for each path (`None`: it isn't in the bin).
        pub fn picks(paths: &[PathBuf]) -> Result<Vec<Option<Pick>>> {
            super::super::trash_picks(paths)
        }

        pub fn orig(pick: &Pick) -> PathBuf {
            super::super::pick_path(pick)
        }

        /// Whether items in this folder can go to a Recycle Bin.
        pub fn available(dir: &Path) -> bool {
            super::super::has_recycle_bin(dir)
        }

        /// Whether `delete` failed because the bin wouldn't take the item (no
        /// bin on that drive, or too big for it), not because of the item.
        pub fn refused(e: &anyhow::Error) -> bool {
            why(e) == Some(Why::NoRoom)
        }

        pub fn why(e: &anyhow::Error) -> Option<Why> {
            e.downcast_ref::<BinError>()?.why
        }

        pub fn restore(picks: Vec<Pick>) -> Result<()> {
            super::super::restore_picks(picks)
        }
    }

    #[cfg(test)]
    pub mod fake {
        use super::*;
        use std::sync::atomic::AtomicU64;

        #[derive(Clone, Debug)]
        pub struct Pick {
            pub orig: PathBuf,
            pub stored: PathBuf,
            seq: u64,
        }

        static BIN: Mutex<Vec<Pick>> = Mutex::new(Vec::new());
        static SEQ: AtomicU64 = AtomicU64::new(0);

        /// Where "recycled" test items go: beside the tests' own folders
        /// (the same drive, so it's a rename).
        pub fn store() -> PathBuf {
            std::env::temp_dir().join(format!("trees-ops-bin-{}", std::process::id()))
        }

        pub fn delete_all<P: AsRef<Path>>(paths: impl IntoIterator<Item = P>) -> Result<()> {
            // As Windows does: one that's refused doesn't stop the others.
            let mut first = Ok(());
            for p in paths {
                let r = delete(p.as_ref());
                first = first.and(r);
            }
            first
        }

        pub fn delete(path: &Path) -> Result<()> {
            if fs::symlink_metadata(path).is_err() {
                bail!("{} doesn't exist", path.display());
            }
            let name = display_name(path);
            if !available(path) {
                bail!("REFUSED: no bin here");
            }
            if name.contains("toobig") {
                bail!("REFUSED: too big for the bin");
            }
            // A file called "held" is open in another program; then no folder
            // around it can go either.
            let held = |p: &Path| display_name(p).contains("held");
            if held(path) || files_below(path).iter().any(|f| held(f)) {
                return Err(BinError { why: Some(Why::InUse), text: Why::InUse.says().into() }.into());
            }
            fs::create_dir_all(store())?;
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let stored = store().join(seq.to_string());
            fs::rename(path, &stored)?;
            BIN.lock().unwrap().push(Pick { orig: path.to_path_buf(), stored, seq });
            if name.contains("squat") {
                // Another program takes the name the moment it's free.
                fs::write(path, "squatter")?;
            }
            Ok(())
        }

        /// Every file below a folder.
        fn files_below(p: &Path) -> Vec<PathBuf> {
            if !is_folder(p) {
                return vec![p.to_path_buf()];
            }
            fs::read_dir(p).into_iter().flatten().flatten().flat_map(|e| files_below(&e.path())).collect()
        }

        pub fn picks(paths: &[PathBuf]) -> Result<Vec<Option<Pick>>> {
            let bin = BIN.lock().unwrap();
            Ok(paths.iter().map(|p| bin.iter().filter(|it| path_key(&it.orig) == path_key(p)).max_by_key(|it| it.seq).cloned()).collect())
        }

        pub fn orig(pick: &Pick) -> PathBuf {
            pick.orig.clone()
        }

        /// Test folders named "nobin" stand for a network share or USB stick.
        pub fn available(dir: &Path) -> bool {
            !dir.components().any(|c| c.as_os_str() == "nobin")
        }

        pub fn refused(e: &anyhow::Error) -> bool {
            e.to_string().starts_with("REFUSED")
        }

        pub fn why(e: &anyhow::Error) -> Option<Why> {
            e.downcast_ref::<BinError>()?.why
        }

        pub fn restore(picks: Vec<Pick>) -> Result<()> {
            for pk in picks {
                if fs::symlink_metadata(&pk.orig).is_ok() {
                    bail!("{} exists again", pk.orig.display());
                }
                fs::rename(&pk.stored, &pk.orig)?;
                BIN.lock().unwrap().retain(|it| it.seq != pk.seq);
            }
            Ok(())
        }

        /// What was "recycled" from inside `dir` and is still in the bin.
        pub fn holding(dir: &Path) -> Vec<PathBuf> {
            BIN.lock().unwrap().iter().filter(|it| it.orig.starts_with(dir)).map(|it| it.orig.clone()).collect()
        }

        /// Empties the stand-in bin of `dir`'s items (test files only).
        pub fn purge(dir: &Path) {
            BIN.lock().unwrap().retain(|it| {
                if it.orig.starts_with(dir) {
                    super::super::remove_staged(&it.stored);
                    false
                } else {
                    true
                }
            });
        }
    }
}

#[cfg(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
type TrashPick = trash::TrashItem;

/// The newest Recycle Bin entry for each path.
#[cfg(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
#[cfg_attr(test, allow(dead_code))]
fn trash_picks(paths: &[PathBuf]) -> Result<Vec<Option<TrashPick>>> {
    let mut newest: HashMap<String, TrashPick> = HashMap::new();
    for it in trash::os_limited::list().map_err(in_words)? {
        let k = path_key(&it.original_path());
        if newest.get(&k).is_none_or(|old| it.time_deleted >= old.time_deleted) {
            newest.insert(k, it);
        }
    }
    Ok(paths
        .iter()
        .map(|p| {
            newest.get(&path_key(p)).cloned().or_else(|| {
                // The bin knows items by their real folder (not through a
                // junction or a mapped drive).
                let real = fs::canonicalize(p.parent()?).ok()?.join(p.file_name()?);
                newest.get(&path_key(&without_verbatim(&real))).cloned()
            })
        })
        .collect())
}

#[cfg(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
#[cfg_attr(test, allow(dead_code))]
fn pick_path(pick: &TrashPick) -> PathBuf {
    pick.original_path()
}

#[cfg(not(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android")))))]
fn pick_path(_pick: &TrashPick) -> PathBuf {
    PathBuf::new()
}

#[cfg(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
#[cfg_attr(test, allow(dead_code))]
fn restore_picks(picks: Vec<TrashPick>) -> Result<()> {
    trash::os_limited::restore_all(picks).map_err(in_words)?;
    Ok(())
}

#[cfg(not(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android")))))]
type TrashPick = ();

#[cfg(not(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android")))))]
fn trash_picks(_paths: &[PathBuf]) -> Result<Vec<Option<TrashPick>>> {
    bail!("restoring from the trash isn't supported on this system")
}

#[cfg(not(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android")))))]
fn restore_picks(_picks: Vec<TrashPick>) -> Result<()> {
    bail!("restoring from the trash isn't supported on this system")
}

/// Total size and item count in the Recycle Bin, for the space view.
#[cfg(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
pub fn recycle_bin_summary() -> Option<(u64, usize)> {
    let items = trash::os_limited::list().ok()?;
    let mut bytes = 0;
    for it in &items {
        if let Ok(trash::TrashItemSize::Bytes(b)) = trash::os_limited::metadata(it).map(|m| m.size) {
            bytes += b;
        }
    }
    Some((bytes, items.len()))
}

#[cfg(not(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android")))))]
pub fn recycle_bin_summary() -> Option<(u64, usize)> {
    None
}

#[cfg(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
pub fn empty_recycle_bin() -> Result<()> {
    let items = trash::os_limited::list().map_err(in_words)?;
    trash::os_limited::purge_all(items).map_err(in_words)?;
    Ok(())
}

#[cfg(not(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android")))))]
pub fn empty_recycle_bin() -> Result<()> {
    bail!("not supported on this system")
}

/// A cloud placeholder (OneDrive Files On-Demand, iCloud, Dropbox online-only
/// and the like): reading its content would download it. Hashing, sampling
/// and previews must skip these unless the user opens the file.
#[cfg(windows)]
pub fn is_cloud_only(md: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    is_cloud_only_attrs(md.file_attributes())
}

#[cfg(not(windows))]
pub fn is_cloud_only(_md: &fs::Metadata) -> bool {
    false
}

/// The same from raw Windows file attributes.
pub fn is_cloud_only_attrs(attrs: u32) -> bool {
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x4_0000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    attrs & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0
}

/// Rename in place, checking the name first. Returns the new path.
pub fn rename(path: &Path, new_name: &str) -> Result<PathBuf> {
    if let Some(why) = crate::entries::invalid_name(new_name) {
        bail!("{why}");
    }
    let target = path.with_file_name(new_name.trim_end());
    if target == path {
        return Ok(target);
    }
    // A case-only rename ("photo" → "Photo") is fine on Windows even though
    // the target "exists" (it's the same file).
    // On a disk where case counts it can be another file.
    if target.exists() && !same_but_case(path, &target) {
        bail!("There's already an item named {new_name} here.");
    }
    fs::rename(path, &target)?;
    Ok(target)
}

/// Two spellings of one file's name.
fn same_but_case(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase() && fs::canonicalize(a).ok() == fs::canonicalize(b).ok()
}

pub fn new_folder(dir: &Path) -> Result<PathBuf> {
    let p = unique_name(dir, "New folder");
    fs::create_dir(&p)?;
    Ok(p)
}

pub fn new_text_file(dir: &Path) -> Result<PathBuf> {
    let p = unique_name(dir, "New Text Document.txt");
    fs::File::create(&p)?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("trees-ops-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Removes a test's folder and empties the stand-in Recycle Bin of its items.
    fn done(d: &Path) {
        bin::purge(d);
        fs::remove_dir_all(d).unwrap();
    }

    fn wait(p: &Progress) {
        while !p.finished.load(Ordering::Acquire) {
            if let Some(_) = p.pending_conflict() {
                p.answer(Conflict::KeepBoth, false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn copy_tree_with_progress() {
        let d = tmp("copy");
        fs::create_dir_all(d.join("src/inner")).unwrap();
        fs::write(d.join("src/a.bin"), vec![7u8; 3_000_000]).unwrap();
        fs::write(d.join("src/inner/b.txt"), "hi").unwrap();
        fs::create_dir(d.join("dst")).unwrap();
        let p = start(OpKind::Copy, vec![d.join("src")], Some(d.join("dst")));
        wait(&p);
        assert!(p.errors.lock().unwrap().is_empty(), "{:?}", p.errors.lock().unwrap());
        assert_eq!(fs::read(d.join("dst/src/inner/b.txt")).unwrap(), b"hi");
        assert_eq!(fs::metadata(d.join("dst/src/a.bin")).unwrap().len(), 3_000_000);
        assert_eq!(p.done_bytes.load(Ordering::Relaxed), 3_000_002);
        assert!((p.fraction() - 1.0).abs() < 1e-6);
        // Undo recycles the copy (skip on CI machines without a trash).
        done(&d);
    }

    #[test]
    fn paste_into_same_folder_keeps_both() {
        let d = tmp("same");
        fs::write(d.join("x.txt"), "1").unwrap();
        let p = start(OpKind::Copy, vec![d.join("x.txt")], Some(d.clone()));
        wait(&p);
        assert!(d.join("x (2).txt").exists());
        done(&d);
    }

    #[test]
    fn move_then_undo() {
        let d = tmp("move");
        fs::create_dir(d.join("to")).unwrap();
        fs::write(d.join("m.txt"), "m").unwrap();
        let p = start(OpKind::Move, vec![d.join("m.txt")], Some(d.join("to")));
        wait(&p);
        assert!(d.join("to/m.txt").exists() && !d.join("m.txt").exists());
        Undo::for_job(&p).unwrap().apply().unwrap();
        assert!(d.join("m.txt").exists() && !d.join("to/m.txt").exists());
        done(&d);
    }

    #[test]
    fn refuses_copy_into_itself() {
        let d = tmp("self");
        fs::create_dir_all(d.join("a/b")).unwrap();
        let p = start(OpKind::Copy, vec![d.join("a")], Some(d.join("a/b")));
        wait(&p);
        assert_eq!(p.errors.lock().unwrap().len(), 1);
        assert!(!d.join("a/b/a").exists());
        done(&d);
    }

    #[test]
    fn conflict_answer_for_all_replaces() {
        let d = tmp("conf");
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join("dst")).unwrap();
        for n in ["1.txt", "2.txt"] {
            fs::write(d.join("src").join(n), "new").unwrap();
            fs::write(d.join("dst").join(n), "old").unwrap();
        }
        let p = start(OpKind::Copy, vec![d.join("src/1.txt"), d.join("src/2.txt")], Some(d.join("dst")));
        let mut asked = 0;
        while !p.finished.load(Ordering::Acquire) {
            if p.pending_conflict().is_some() {
                asked += 1;
                p.answer(Conflict::Replace, true);
                while p.pending_conflict().is_some() {
                    std::thread::yield_now();
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(asked, 1, "the second clash uses the 'for all' answer");
        assert_eq!(fs::read_to_string(d.join("dst/2.txt")).unwrap(), "new");
        // The old files went to the Recycle Bin, and undo brings them back.
        assert_eq!(p.steps.lock().unwrap().iter().filter(|s| s.replaced).count(), 2);
        let u = Undo::for_job(&p).unwrap();
        assert_eq!(u.label(), "Undo copy of 2 items (and bring back 2 replaced items)");
        u.apply().unwrap();
        assert_eq!(fs::read_to_string(d.join("dst/1.txt")).unwrap(), "old");
        assert_eq!(fs::read_to_string(d.join("dst/2.txt")).unwrap(), "old");
        assert_eq!(fs::read_dir(d.join("dst")).unwrap().count(), 2, "no staging files left");
        done(&d);
    }

    /// Answer every clash with `c` (for all) and wait for the job.
    fn run_answering(kind: OpKind, src: Vec<PathBuf>, dst: PathBuf, c: Conflict) -> Arc<Progress> {
        let p = start(kind, src, Some(dst));
        while !p.finished.load(Ordering::Acquire) {
            if p.pending_conflict().is_some() {
                p.answer(c, true);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        p
    }

    #[test]
    fn replace_never_puts_a_file_over_a_folder() {
        let d = tmp("fileoverdir");
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join("dst/Photos/2024")).unwrap();
        fs::write(d.join("dst/Photos/2024/keep.jpg"), "precious").unwrap();
        fs::write(d.join("src/Photos"), "a file without extension").unwrap();
        let p = run_answering(OpKind::Copy, vec![d.join("src/Photos")], d.join("dst"), Conflict::Replace);
        assert_eq!(p.errors.lock().unwrap().len(), 1);
        assert_eq!(fs::read_to_string(d.join("dst/Photos/2024/keep.jpg")).unwrap(), "precious");
        // And a folder over a file.
        fs::create_dir_all(d.join("src2/notes")).unwrap();
        fs::write(d.join("dst/notes"), "keep me").unwrap();
        let p = run_answering(OpKind::Move, vec![d.join("src2/notes")], d.join("dst"), Conflict::Replace);
        assert_eq!(p.errors.lock().unwrap().len(), 1);
        assert_eq!(fs::read_to_string(d.join("dst/notes")).unwrap(), "keep me");
        assert!(d.join("src2/notes").is_dir());
        done(&d);
    }

    #[test]
    fn replace_on_move_recycles_and_undo_restores() {
        let d = tmp("mvrepl");
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join("dst")).unwrap();
        fs::write(d.join("src/a.txt"), "new").unwrap();
        fs::write(d.join("dst/a.txt"), "old").unwrap();
        let p = run_answering(OpKind::Move, vec![d.join("src/a.txt")], d.join("dst"), Conflict::Replace);
        assert!(p.errors.lock().unwrap().is_empty(), "{:?}", p.errors.lock().unwrap());
        assert_eq!(fs::read_to_string(d.join("dst/a.txt")).unwrap(), "new");
        assert!(!d.join("src/a.txt").exists());
        Undo::for_job(&p).unwrap().apply().unwrap();
        assert_eq!(fs::read_to_string(d.join("src/a.txt")).unwrap(), "new");
        assert_eq!(fs::read_to_string(d.join("dst/a.txt")).unwrap(), "old");
        done(&d);
    }

    #[test]
    fn undo_of_a_merge_keeps_the_existing_folder() {
        let d = tmp("mergeundo");
        fs::create_dir_all(d.join("src/F")).unwrap();
        fs::create_dir_all(d.join("dst/F")).unwrap();
        fs::write(d.join("src/F/new.txt"), "n").unwrap();
        fs::write(d.join("dst/F/mine.txt"), "m").unwrap();
        for kind in [OpKind::Copy, OpKind::Move] {
            let p = run_answering(kind, vec![d.join("src/F")], d.join("dst"), Conflict::Replace);
            assert!(p.errors.lock().unwrap().is_empty(), "{:?}", p.errors.lock().unwrap());
            assert!(d.join("dst/F/new.txt").exists());
            Undo::for_job(&p).unwrap().apply().unwrap();
            assert_eq!(fs::read_to_string(d.join("dst/F/mine.txt")).unwrap(), "m", "{kind:?}");
            assert!(!d.join("dst/F/new.txt").exists(), "{kind:?}");
            assert!(d.join("src/F/new.txt").exists(), "{kind:?}");
        }
        done(&d);
    }

    #[test]
    fn saving_over_a_file_keeps_the_old_one_in_the_bin() {
        let d = tmp("write-over");
        let p = d.join("a.png");
        fs::write(&p, "old").unwrap();
        write_over(&p, b"new").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"new");
        assert!(bin::picks(&[p.clone()]).unwrap()[0].is_some());
        assert_ne!(write_new(&d, "a.png", b"two").unwrap(), p);
        assert_eq!(fs::read(&p).unwrap(), b"new");
        // The last step fails: the old one comes back.
        let f = d.join("norename.png");
        fs::write(&f, "old").unwrap();
        assert!(write_over(&f, b"new").unwrap_err().to_string().contains("put back"));
        assert_eq!(fs::read(&f).unwrap(), b"old");
        // The name is taken at once: nothing is lost, and the message says where.
        let f = d.join("squat.png");
        fs::write(&f, "old").unwrap();
        assert!(write_over(&f, b"new").unwrap_err().to_string().contains("Recycle Bin"));
        assert_eq!(fs::read(&f).unwrap(), b"squatter");
        assert_eq!(fs::read_dir(&d).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".part")).count(), 1);
        // No bin there: nothing changes, and nothing is left over.
        let n = d.join("nobin");
        fs::create_dir(&n).unwrap();
        fs::write(n.join("b.png"), "old").unwrap();
        assert!(write_over(&n.join("b.png"), b"new").is_err());
        assert_eq!(fs::read(n.join("b.png")).unwrap(), b"old");
        assert_eq!(fs::read_dir(&n).unwrap().count(), 1);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn rename_rules() {
        let d = tmp("ren");
        fs::write(d.join("a.txt"), "").unwrap();
        fs::write(d.join("b.txt"), "").unwrap();
        assert!(rename(&d.join("a.txt"), "b.txt").is_err());
        assert!(rename(&d.join("a.txt"), "bad:name").is_err());
        let n = rename(&d.join("a.txt"), "c.txt").unwrap();
        assert_eq!(n, d.join("c.txt"));
        Undo::Renamed { from: d.join("a.txt"), to: n }.apply().unwrap();
        assert!(d.join("a.txt").exists());
        assert_eq!(new_folder(&d).unwrap(), d.join("New folder"));
        assert_eq!(new_folder(&d).unwrap(), d.join("New folder (2)"));
        done(&d);
    }

    #[test]
    fn cloud_placeholders_are_recognised() {
        assert!(is_cloud_only_attrs(0x40_0000 | 0x20), "OneDrive online-only (RECALL_ON_DATA_ACCESS)");
        assert!(is_cloud_only_attrs(0x4_0000), "RECALL_ON_OPEN");
        assert!(is_cloud_only_attrs(0x1000), "OFFLINE");
        assert!(!is_cloud_only_attrs(0x20 | 0x1 | 0x2), "archive, read-only, hidden: a normal file");
        assert!(!is_cloud_only_attrs(0x80_0000 | 0x20), "pinned (always keep on this device) is local");
        let d = tmp("cloud");
        fs::write(d.join("local.txt"), "here").unwrap();
        assert!(!is_cloud_only(&fs::metadata(d.join("local.txt")).unwrap()));
        done(&d);
    }

    #[test]
    fn tests_never_use_the_real_recycle_bin() {
        // Undo of a copy and Replace both "recycle": in tests that's the
        // stand-in bin beside the test folders, never the drive's Recycle Bin.
        let d = tmp("fakebin");
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join("dst")).unwrap();
        fs::write(d.join("src/c.txt"), "copy me").unwrap();
        let p = start(OpKind::Copy, vec![d.join("src/c.txt")], Some(d.join("dst")));
        wait(&p);
        Undo::for_job(&p).unwrap().apply().unwrap();
        assert!(!d.join("dst/c.txt").exists());
        assert_eq!(bin::holding(&d), vec![d.join("dst/c.txt")]);
        assert!(bin::store().starts_with(std::env::temp_dir()));
        // Restoring works the same way as with the real bin.
        bin::restore(bin::picks(&[d.join("dst/c.txt")]).unwrap().into_iter().flatten().collect()).unwrap();
        assert_eq!(fs::read_to_string(d.join("dst/c.txt")).unwrap(), "copy me");
        assert!(bin::holding(&d).is_empty());
        assert!(bin::picks(&[d.join("nothing.txt")]).unwrap()[0].is_none());
        done(&d);
        assert!(bin::holding(&d).is_empty());
    }

    #[test]
    fn a_copy_never_goes_into_or_over_something_there() {
        let d = tmp("halfcopy");
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join("dst")).unwrap();
        // A single file: the clash appears after the check; nothing is truncated.
        let pr = Progress::new(OpKind::Copy);
        fs::write(d.join("dst/x.txt"), "someone else's").unwrap();
        fs::write(d.join("src/x.txt"), "mine").unwrap();
        let meta = fs::metadata(d.join("src/x.txt")).unwrap();
        assert!(copy_file(&pr, &d.join("src/x.txt"), &d.join("dst/x.txt"), &meta).is_err());
        assert_eq!(fs::read_to_string(d.join("dst/x.txt")).unwrap(), "someone else's");
        // And a folder copy never merges into one that appeared.
        fs::create_dir_all(d.join("dst/G")).unwrap();
        fs::write(d.join("dst/G/theirs.txt"), "t").unwrap();
        fs::create_dir_all(d.join("src/G")).unwrap();
        assert!(copy_new(&pr, &d.join("src/G"), &d.join("dst/G")).is_err());
        assert_eq!(fs::read_to_string(d.join("dst/G/theirs.txt")).unwrap(), "t");
        done(&d);
    }


    /// Wait without answering anything.
    fn finish(p: &Progress) {
        while !p.finished.load(Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn undos_run_one_after_another_on_their_own_thread() {
        let d = tmp("undoqueue");
        fs::write(d.join("a.txt"), "x").unwrap();
        rename(&d.join("a.txt"), "b.txt").unwrap();
        rename(&d.join("b.txt"), "c.txt").unwrap();
        let first = Progress::new(OpKind::Undo); // still running
        let later = start_undo(Undo::Renamed { from: d.join("b.txt"), to: d.join("c.txt") }, vec![first.clone()]);
        let last = start_undo(Undo::Renamed { from: d.join("a.txt"), to: d.join("b.txt") }, vec![first.clone(), later.clone()]);
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert_eq!(names(&d), ["c.txt"], "waits its turn");
        first.finished.store(true, Ordering::Release);
        finish(&last);
        assert!(errors(&later).is_empty() && errors(&last).is_empty());
        assert_eq!(names(&d), ["a.txt"]);
        // Cancelled before its turn: it does nothing.
        let never = start_undo(Undo::Created(d.join("a.txt")), vec![Progress::new(OpKind::Undo)]);
        never.request_cancel();
        finish(&never);
        assert!(never.done.lock().unwrap().is_empty());
        assert_eq!(names(&d), ["a.txt"]);
        done(&d);
    }

    #[test]
    fn a_failed_undo_can_be_tried_again() {
        let d = tmp("undoagain");
        fs::write(d.join("new.txt"), "x").unwrap();
        fs::write(d.join("old.txt"), "in the way").unwrap();
        let p = start_undo(Undo::Renamed { from: d.join("old.txt"), to: d.join("new.txt") }, Vec::new());
        finish(&p);
        assert!(errors(&p)[0].contains("exists again"), "{:?}", errors(&p));
        let again = p.again.lock().unwrap().take().unwrap();
        fs::remove_file(d.join("old.txt")).unwrap();
        let p = start_undo(again, Vec::new());
        finish(&p);
        assert!(errors(&p).is_empty());
        assert_eq!(names(&d), ["old.txt"]);
        // Nothing left to undo: no second try.
        assert!(Undo::Created(d.join("gone")).left().is_none());
        done(&d);
    }

    #[test]
    fn changes_to_the_same_files_are_told_apart() {
        let gone = |p: &str| Undo::Recycled(vec![p.into()]);
        let moved = |from: &str, to: &str| {
            let step = Step { from: from.into(), to: to.into(), arrived: true, replaced: false, pick: None };
            Undo::Transferred { moved: true, steps: vec![step], kept: Vec::new() }
        };
        assert!(gone("/x/a.txt").meets(&gone("/x/a.txt")));
        assert!(!gone("/x/a.txt").meets(&gone("/x/b.txt")));
        assert!(!gone("/x/a").meets(&gone("/x/ab")), "only a longer name");
        assert!(moved("/x/f", "/y/f").meets(&Undo::Renamed { from: "/y/f".into(), to: "/y/g".into() }));
        assert!(moved("/x/f", "/y/f").meets(&gone("/y")), "the folder around it");
        assert!(gone("/y").meets(&moved("/x/f", "/y/f")));
    }

    #[test]
    fn undoing_a_change_of_case_works() {
        let d = tmp("undocase");
        fs::write(d.join("photo.txt"), "x").unwrap();
        let to = rename(&d.join("photo.txt"), "Photo.txt").unwrap();
        Undo::Renamed { from: d.join("photo.txt"), to }.apply().unwrap();
        assert_eq!(names(&d), ["photo.txt"]);
        done(&d);
    }

    #[test]
    fn a_job_that_crashes_still_ends() {
        let p = Progress::new(OpKind::Copy);
        p.work(|| {
            let _held = p.errors.lock().unwrap();
            panic!("test");
        });
        assert!(p.finished.load(Ordering::Acquire));
        assert_eq!(errors(&p).len(), 1, "and what it held can be read");
    }

    #[test]
    fn a_recycle_that_half_works_offers_undo_for_what_went() {
        let d = tmp("halfbin");
        for n in ["a.txt", "toobig.txt", "z.txt"] {
            fs::write(d.join(n), n).unwrap();
        }
        let p = start(OpKind::Recycle, vec![d.join("a.txt"), d.join("toobig.txt"), d.join("z.txt")], None);
        finish(&p);
        assert_eq!(errors(&p).len(), 1);
        assert_eq!(names(&d), ["toobig.txt"], "one that can't go doesn't stop the others");
        let u = Undo::for_job(&p).unwrap();
        assert_eq!(u.label(), "Restore 2 items from the Recycle Bin");
        u.apply().unwrap();
        assert_eq!(names(&d), ["a.txt", "toobig.txt", "z.txt"]);
        done(&d);
    }

    /// A 9 GB shader cache with a few files held open was reported as cleared
    /// when nothing had gone.
    #[test]
    fn a_cache_in_use_gives_up_what_it_can_and_says_so() {
        let d = tmp("cachehalf");
        let dir = d.join("AppData/Local/Maker/DXCache");
        fs::create_dir_all(dir.join("sub")).unwrap();
        for (n, size) in [("a.bin", 3000), ("held.bin", 100), ("sub/b.bin", 2000), ("sub/held.bin", 50)] {
            fs::write(dir.join(n), vec![0; size]).unwrap();
        }
        let p = start(OpKind::Recycle, vec![dir.clone()], None);
        finish(&p);
        assert_eq!(names(&dir), ["held.bin", "sub"]);
        assert_eq!(names(&dir.join("sub")), ["held.bin"]);
        let e = p.emptied.lock().unwrap().clone();
        assert_eq!(e, [Emptied { folder: dir.clone(), went: 5000, stayed: 150, files_stayed: 2 }]);
        let gone: Vec<_> = p.done.lock().unwrap().iter().map(|x| x.0.clone()).collect();
        assert!(!gone.contains(&dir) && gone.len() == 2, "{gone:?}");
        let says = &errors(&p)[0];
        assert!(says.starts_with("Maker DXCache: ") && says.contains("2 files in use") && says.contains("graphics card"), "{says}");
        Undo::for_job(&p).unwrap().apply().unwrap();
        assert_eq!(names(&dir), ["a.bin", "held.bin", "sub"]);
        assert_eq!(names(&dir.join("sub")), ["b.bin", "held.bin"]);
        done(&d);
    }

    #[test]
    fn a_folder_of_yours_in_use_stays_whole() {
        let d = tmp("wholeheld");
        fs::create_dir(d.join("trip")).unwrap();
        for n in ["trip/a.jpg", "trip/held.jpg", "b.txt"] {
            fs::write(d.join(n), "x").unwrap();
        }
        let p = start(OpKind::Recycle, vec![d.join("trip"), d.join("b.txt")], None);
        finish(&p);
        assert_eq!(names(&d), ["trip"]);
        assert_eq!(names(&d.join("trip")), ["a.jpg", "held.jpg"]);
        assert_eq!(errors(&p), ["trip wasn't moved to the Recycle Bin: it's in use. Close the program that has it open and try again."]);
        assert!(p.emptied.lock().unwrap().is_empty());
        done(&d);
    }

    #[cfg(windows)]
    #[test]
    fn errors_from_windows_are_in_words() {
        let os = |code: u32, d: &str| in_words(trash::Error::Os { code: code as i32, description: d.into() });
        // What a shader cache in use really gave.
        let e = os(0x8027_0028, r"windows error: C:\Users\x\DXCache: the destination is in use by another process (0x80270028)");
        assert_eq!((e.why, e.to_string().as_str()), (Some(Why::InUse), Why::InUse.says()));
        assert_eq!(os(0x8027_0021, "").why, Some(Why::Denied));
        assert_eq!(os(windows::Win32::UI::Shell::COPYENGINE_E_RECYCLE_SIZE_TOO_BIG.0 as u32, "").why, Some(Why::NoRoom));
        let other = os(0x8007_0017, r"windows error: C:\x: Data error (cyclic redundancy check). (0x80070017)");
        assert_eq!((other.why, other.to_string().as_str()), (None, "Data error (cyclic redundancy check)."));
        for e in [trash::Error::Unknown { description: "x".into() }, trash::Error::TargetedRoot] {
            let t = in_words(e).to_string();
            assert!(!t.contains('{') && !t.contains("trash"), "{t}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_still_says_it_came_from_the_internet() {
        let d = tmp("origin");
        fs::write(d.join("setup.exe"), "x").unwrap();
        let mark = |p: PathBuf| PathBuf::from(format!("{}:Zone.Identifier", p.display()));
        fs::write(mark(d.join("setup.exe")), "[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
        fs::File::options().write(true).open(d.join("setup.exe")).unwrap().set_modified(old).unwrap();
        fs::create_dir(d.join("to")).unwrap();
        let p = start(OpKind::Copy, vec![d.join("setup.exe")], Some(d.join("to")));
        finish(&p);
        assert!(errors(&p).is_empty());
        assert!(read(mark(d.join("to").join("setup.exe"))).contains("ZoneId=3"));
        let when = |p: PathBuf| fs::metadata(p).unwrap().modified().unwrap();
        assert_eq!(when(d.join("setup.exe")), when(d.join("to").join("setup.exe")), "and keeps its date");
        done(&d);
    }

    fn errors(p: &Progress) -> Vec<String> {
        p.errors.lock().unwrap().clone()
    }

    fn read(p: PathBuf) -> String {
        fs::read_to_string(&p).unwrap_or_else(|e| format!("<{}: {e}>", p.display()))
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    /// src/<name> = "new" and <dst>/<name> = "old".
    fn clash(d: &Path, dst: &str, name: &str) -> (PathBuf, PathBuf) {
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join(dst)).unwrap();
        fs::write(d.join("src").join(name), "new").unwrap();
        fs::write(d.join(dst).join(name), "old").unwrap();
        (d.join("src").join(name), d.join(dst))
    }

    /// Open a file so that nobody else can do what `share` leaves out.
    /// 0: not even read it. 1 (FILE_SHARE_READ): read it, but not rename or
    /// delete it, which makes a move copy, like a move to another drive.
    #[cfg(windows)]
    fn hold(p: PathBuf, share: u32) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new().read(true).share_mode(share).open(p).unwrap()
    }

    #[cfg(windows)]
    fn junction(at: &Path, to: &Path) {
        make_junction(at, to).unwrap();
        assert!(fs::symlink_metadata(at).unwrap().is_symlink());
    }

    #[test]
    fn without_a_bin_replace_asks_first_and_never_destroys_silently() {
        let d = tmp("nobin-ask");
        let (src, dst) = clash(&d, "nobin", "a.txt");
        for (kind, answer) in [(OpKind::Copy, Conflict::Skip), (OpKind::Copy, Conflict::Replace), (OpKind::Move, Conflict::Replace)] {
            let p = start(kind, vec![src.clone()], Some(dst.clone()));
            while p.pending_conflict().is_none() {
                std::thread::yield_now();
            }
            assert!(p.replace_is_permanent());
            assert_eq!(p.done_bytes.load(Ordering::Relaxed), 0, "asked before copying anything");
            assert_eq!(names(&dst), ["a.txt"]);
            p.answer(answer, false);
            finish(&p);
            // A plain Replace isn't enough to delete for good.
            assert_eq!(errors(&p).len(), (answer == Conflict::Replace) as usize);
            assert_eq!((read(src.clone()), read(dst.join("a.txt"))), ("new".into(), "old".into()));
            assert_eq!(names(&dst), ["a.txt"]);
        }
        // With a bin, it's the normal question.
        let (src, dst) = clash(&d, "dst", "a.txt");
        let p = start(OpKind::Copy, vec![src], Some(dst));
        while p.pending_conflict().is_none() {
            std::thread::yield_now();
        }
        assert!(!p.replace_is_permanent());
        p.request_cancel();
        finish(&p);
        done(&d);
    }

    #[test]
    fn replace_permanently_works_and_isnt_offered_for_undo() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let d = tmp("nobin-yes");
            let (src, dst) = clash(&d, "nobin", "a.txt");
            let mut ro = fs::metadata(dst.join("a.txt")).unwrap().permissions();
            ro.set_readonly(true); // read-only old files go too
            fs::set_permissions(dst.join("a.txt"), ro).unwrap();
            let p = run_answering(kind, vec![src.clone()], dst.clone(), Conflict::ReplacePermanently);
            assert!(errors(&p).is_empty(), "{:?}", errors(&p));
            assert_eq!(read(dst.join("a.txt")), "new");
            assert_eq!(names(&dst), ["a.txt"], "nothing left aside");
            assert_eq!(src.exists(), kind == OpKind::Copy);
            assert_eq!(p.replaced_for_good.load(Ordering::Relaxed), 1);
            assert!(Undo::for_job(&p).is_none());
            assert!(bin::holding(&d).is_empty());
            done(&d);
        }
    }

    #[test]
    fn a_failed_permanent_replace_puts_the_old_file_back() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let d = tmp("nobin-fail");
            let (src, dst) = clash(&d, "nobin", "norename.txt");
            let p = run_answering(kind, vec![src.clone()], dst.clone(), Conflict::ReplacePermanently);
            assert_eq!(errors(&p).len(), 1);
            assert_eq!((read(src), read(dst.join("norename.txt"))), ("new".into(), "old".into()), "{kind:?}");
            assert_eq!(names(&dst), ["norename.txt"]);
            done(&d);
        }
    }

    #[test]
    fn replace_for_all_doesnt_cover_deleting_for_good() {
        let d = tmp("allbin");
        let (a, dst) = clash(&d, "dst", "a.txt");
        let (big, _) = clash(&d, "dst", "toobig.txt");
        for last in [Conflict::Skip, Conflict::KeepBoth, Conflict::ReplacePermanently] {
            let (a, big) = (a.clone(), big.clone());
            let p = start(OpKind::Copy, vec![a, big.clone()], Some(dst.clone()));
            let mut asked = Vec::new();
            while !p.finished.load(Ordering::Acquire) {
                if p.pending_conflict().is_some() {
                    let good = p.replace_is_permanent();
                    asked.push(good);
                    if good {
                        // The bin refused after the copy: the old one is still there.
                        assert_eq!(read(dst.join("toobig.txt")), "old");
                    }
                    p.answer(if good { last } else { Conflict::Replace }, true);
                    while p.pending_conflict().is_some() && !p.finished.load(Ordering::Acquire) && p.replace_is_permanent() == good {
                        std::thread::yield_now();
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(asked, [false, true], "{last:?}");
            assert!(errors(&p).is_empty(), "{:?}", errors(&p));
            assert_eq!(read(dst.join("a.txt")), "new");
            assert_eq!(read(big), "new");
            match last {
                Conflict::Skip => assert_eq!(names(&dst), ["a.txt", "toobig.txt"]),
                Conflict::KeepBoth => {
                    assert_eq!(names(&dst), ["a.txt", "toobig (2).txt", "toobig.txt"]);
                    assert_eq!(read(dst.join("toobig.txt")), "old");
                }
                _ => assert_eq!(read(dst.join("toobig.txt")), "new"),
            }
        }
        done(&d);
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_copy_skips_what_it_cant_read() {
        let d = tmp("skipcopy");
        fs::create_dir_all(d.join("src/F/inner")).unwrap();
        fs::create_dir_all(d.join("dst")).unwrap();
        for n in ["a.txt", "locked.txt", "z.txt", "inner/b.txt", "inner/locked2.txt"] {
            fs::write(d.join("src/F").join(n), n).unwrap();
        }
        let l = (hold(d.join("src/F/locked.txt"), 0), hold(d.join("src/F/inner/locked2.txt"), 0));
        let p = start(OpKind::Copy, vec![d.join("src/F")], Some(d.join("dst")));
        wait(&p);
        let e = errors(&p);
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(e[0].starts_with("Skipped 2 items") && e[0].contains("\nlocked.txt") && e[0].contains("\nlocked2.txt"), "{}", e[0]);
        assert_eq!(names(&d.join("dst/F")), ["a.txt", "inner", "z.txt"]);
        assert_eq!(names(&d.join("dst/F/inner")), ["b.txt"]);
        assert!((p.fraction() - 1.0).abs() < 1e-6);
        // The same through a merge.
        let p = run_answering(OpKind::Copy, vec![d.join("src/F")], d.join("dst"), Conflict::Replace);
        assert!(errors(&p)[0].starts_with("Skipped 2 items"), "{:?}", errors(&p));
        // A single file that can't be read is an error, and leaves nothing.
        fs::create_dir_all(d.join("dst2")).unwrap();
        let p = start(OpKind::Copy, vec![d.join("src/F/locked.txt")], Some(d.join("dst2")));
        wait(&p);
        assert_eq!(errors(&p).len(), 1);
        assert!(names(&d.join("dst2")).is_empty());
        drop(l);
        done(&d);
    }

    #[cfg(windows)]
    #[test]
    fn a_partial_move_keeps_the_originals_that_failed() {
        let d = tmp("partmove");
        fs::create_dir_all(d.join("src/F/inner")).unwrap();
        fs::create_dir_all(d.join("dst")).unwrap();
        for n in ["a.txt", "unreadable.txt", "stuck.txt", "inner/b.txt"] {
            fs::write(d.join("src/F").join(n), n).unwrap();
        }
        // An open file inside means the folder can't just be renamed.
        let l = (hold(d.join("src/F/unreadable.txt"), 0), hold(d.join("src/F/stuck.txt"), 1));
        let p = start(OpKind::Move, vec![d.join("src/F")], Some(d.join("dst")));
        wait(&p);
        let e = errors(&p);
        assert_eq!(e.len(), 2, "{e:?}");
        assert!(e[0].starts_with("Skipped 1 item ") && e[0].contains("unreadable.txt"), "{}", e[0]);
        assert!(e[1].contains("both places") && e[1].contains("stuck.txt"), "{}", e[1]);
        assert_eq!(names(&d.join("src/F")), ["stuck.txt", "unreadable.txt"]);
        assert_eq!(names(&d.join("dst/F")), ["a.txt", "inner", "stuck.txt"]);
        drop(l);
        // Undo puts the rest back into the folder that stayed.
        Undo::for_job(&p).unwrap().apply().unwrap();
        assert_eq!(names(&d.join("src/F")), ["a.txt", "inner", "stuck.txt", "unreadable.txt"]);
        assert_eq!(read(d.join("src/F/inner/b.txt")), "inner/b.txt");
        assert!(names(&d.join("dst")).is_empty());
        done(&d);
    }

    #[test]
    fn a_move_only_removes_what_was_copied() {
        // The part of a move across drives after the copy.
        let d = tmp("onlycopied");
        fs::create_dir_all(d.join("F/sub")).unwrap();
        for n in ["same.txt", "changed.txt", "sub/x.txt"] {
            fs::write(d.join("F").join(n), "1").unwrap();
        }
        let p = Progress::new(OpKind::Move);
        let log = copy_new(&p, &d.join("F"), &d.join("G")).unwrap();
        fs::write(d.join("F/changed.txt"), "longer now").unwrap();
        fs::write(d.join("F/sub/late.txt"), "arrived later").unwrap();
        remove_originals(&p, &log);
        assert_eq!(names(&d.join("F")), ["changed.txt", "sub"]);
        assert_eq!(names(&d.join("F/sub")), ["late.txt"]);
        assert_eq!(p.kept.lock().unwrap().len(), 1);
        done(&d);
    }

    #[cfg(windows)]
    #[test]
    fn junctions_are_made_again_and_never_followed() {
        let d = tmp("junc");
        fs::create_dir_all(d.join("outside")).unwrap();
        fs::write(d.join("outside/o.txt"), "o").unwrap();
        fs::create_dir_all(d.join("src/F/real")).unwrap();
        fs::create_dir_all(d.join("dst")).unwrap();
        fs::write(d.join("src/F/real/r.txt"), "r").unwrap();
        junction(&d.join("src/F/out"), &d.join("outside"));
        junction(&d.join("src/F/loop"), &d.join("src/F"));
        junction(&d.join("src/F/in"), &d.join("src/F/real"));
        let check = |g: &Path| {
            assert_eq!(names(g), ["in", "loop", "out", "real"]);
            for l in ["in", "loop", "out"] {
                assert!(fs::symlink_metadata(g.join(l)).unwrap().is_symlink(), "{l}");
            }
            let to = |l: &str| fs::canonicalize(g.join(l)).unwrap();
            assert_eq!(to("out"), fs::canonicalize(d.join("outside")).unwrap());
            // Links inside the tree lead into the copy, not the original.
            assert_eq!(to("loop"), fs::canonicalize(g).unwrap());
            assert_eq!(to("in"), fs::canonicalize(g.join("real")).unwrap());
            assert_eq!(read(g.join("in/r.txt")), "r");
        };
        let p = start(OpKind::Copy, vec![d.join("src/F")], Some(d.join("dst")));
        wait(&p);
        assert!(errors(&p).is_empty(), "{:?}", errors(&p));
        check(&d.join("dst/F"));
        // A move that has to copy: the links go, what they point to stays.
        let p = Progress::new(OpKind::Move);
        let log = copy_new(&p, &d.join("src/F"), &d.join("dst/G")).unwrap();
        remove_originals(&p, &log);
        assert!(p.kept.lock().unwrap().is_empty());
        assert!(!present(&d.join("src/F")));
        check(&d.join("dst/G"));
        assert_eq!(read(d.join("outside/o.txt")), "o");
        // A link replaces a link, never a real folder.
        fs::create_dir_all(d.join("dst2/out")).unwrap();
        fs::write(d.join("dst2/out/mine.txt"), "m").unwrap();
        let p = run_answering(OpKind::Copy, vec![d.join("dst/F/out")], d.join("dst2"), Conflict::Replace);
        assert_eq!(errors(&p).len(), 1);
        assert_eq!(read(d.join("dst2/out/mine.txt")), "m");
        let p = run_answering(OpKind::Copy, vec![d.join("dst/F/out")], d.join("dst/G"), Conflict::Replace);
        assert!(errors(&p).is_empty(), "{:?}", errors(&p));
        assert_eq!(read(d.join("outside/o.txt")), "o");
        // Moving a file "into" its own folder through a junction does nothing.
        junction(&d.join("alias"), &d.join("outside"));
        let p = start(OpKind::Move, vec![d.join("outside/o.txt")], Some(d.join("alias")));
        wait(&p);
        assert_eq!(names(&d.join("outside")), ["o.txt"]);
        done(&d);
        assert!(!d.exists());
    }

    #[test]
    fn a_replace_that_fails_at_the_end_puts_the_old_item_back() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let d = tmp("putback");
            let (src, dst) = clash(&d, "dst", "norename.txt");
            let p = run_answering(kind, vec![src.clone()], dst.clone(), Conflict::Replace);
            assert!(errors(&p)[0].contains("put back"), "{:?}", errors(&p));
            assert_eq!((read(src), read(dst.join("norename.txt"))), ("new".into(), "old".into()), "{kind:?}");
            assert_eq!(names(&dst), ["norename.txt"]);
            assert!(bin::holding(&d).is_empty());
            assert!(Undo::for_job(&p).is_none());
            done(&d);
        }
    }

    #[test]
    fn a_replace_that_cant_put_the_old_item_back_offers_undo() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let d = tmp("squat");
            let (src, dst) = clash(&d, "dst", "squat.txt");
            // Something else takes the name as soon as the old one is binned.
            let p = run_answering(kind, vec![src.clone()], dst.clone(), Conflict::Replace);
            assert!(errors(&p)[0].contains("Undo brings it back"), "{:?}", errors(&p));
            assert_eq!((read(src), read(dst.join("squat.txt"))), ("new".into(), "squatter".into()));
            assert_eq!(names(&dst), ["squat.txt"]);
            let u = Undo::for_job(&p).unwrap();
            assert_eq!(u.label(), "Bring back 1 replaced item");
            // Never over the squatter; once that's gone, the old one returns.
            assert!(u.clone().apply().is_err());
            assert_eq!(read(dst.join("squat.txt")), "squatter");
            fs::remove_file(dst.join("squat.txt")).unwrap();
            u.apply().unwrap();
            assert_eq!(read(dst.join("squat.txt")), "old");
            done(&d);
        }
    }

    #[cfg(windows)]
    #[test]
    fn undo_restores_replaced_items_even_if_an_original_couldnt_be_removed() {
        let d = tmp("stuckundo");
        let (a, dst) = clash(&d, "dst", "a.txt");
        let (b, _) = clash(&d, "dst", "b.txt");
        let l = hold(a.clone(), 1); // can be copied, not removed
        let p = run_answering(OpKind::Move, vec![a.clone(), b.clone()], dst.clone(), Conflict::Replace);
        assert!(errors(&p).len() == 1 && errors(&p)[0].contains("a.txt"), "{:?}", errors(&p));
        assert!(a.exists() && !b.exists());
        assert_eq!((read(dst.join("a.txt")), read(dst.join("b.txt"))), ("new".into(), "new".into()));
        Undo::for_job(&p).unwrap().apply().unwrap();
        assert_eq!((read(a), read(b)), ("new".into(), "new".into()));
        assert_eq!((read(dst.join("a.txt")), read(dst.join("b.txt"))), ("old".into(), "old".into()));
        assert_eq!(names(&dst), ["a.txt", "b.txt"]);
        drop(l);
        done(&d);
    }

    #[test]
    fn one_collision_doesnt_stop_the_rest_of_an_undo() {
        let d = tmp("collide");
        let (a, dst) = clash(&d, "dst", "a.txt");
        let (b, _) = clash(&d, "dst", "b.txt");
        fs::write(d.join("src/c.txt"), "c").unwrap();
        fs::write(d.join("src/e.txt"), "e").unwrap();
        let p = run_answering(OpKind::Move, vec![d.join("src/e.txt"), a.clone(), b.clone(), d.join("src/c.txt")], dst.clone(), Conflict::Replace);
        assert!(errors(&p).is_empty());
        // Two names are taken again: one of a replaced item, one of a plain move.
        fs::write(&b, "mine").unwrap();
        fs::write(d.join("src/c.txt"), "mine too").unwrap();
        let e = Undo::for_job(&p).unwrap().apply().unwrap_err().to_string();
        assert!(e.starts_with("2 problems") && e.contains("b (2).txt") && e.contains("c.txt"), "{e}");
        assert_eq!((read(dst.join("a.txt")), read(dst.join("b.txt"))), ("old".into(), "old".into()));
        assert_eq!((read(a), read(d.join("src/e.txt"))), ("new".into(), "e".into()));
        assert_eq!((read(b), read(d.join("src/b (2).txt"))), ("mine".into(), "new".into()));
        assert_eq!((read(d.join("src/c.txt")), read(dst.join("c.txt"))), ("mine too".into(), "c".into()));
        done(&d);
    }

    #[test]
    fn undo_when_the_same_name_was_replaced_twice() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let d = tmp("twice");
            for n in ["1", "2", "dst"] {
                fs::create_dir_all(d.join(n)).unwrap();
                fs::write(d.join(n).join("x.txt"), n).unwrap();
            }
            // And a folder moved in whole, then merged into with a clash.
            for n in ["1", "2"] {
                fs::create_dir_all(d.join(n).join("F")).unwrap();
                fs::write(d.join(n).join("F/y.txt"), n).unwrap();
            }
            let src = ["1/x.txt", "2/x.txt", "1/F", "2/F"].map(|s| d.join(s)).to_vec();
            let p = run_answering(kind, src, d.join("dst"), Conflict::Replace);
            assert!(errors(&p).is_empty(), "{:?}", errors(&p));
            assert_eq!((read(d.join("dst/x.txt")), read(d.join("dst/F/y.txt"))), ("2".into(), "2".into()));
            Undo::for_job(&p).unwrap().apply().unwrap();
            assert_eq!(read(d.join("dst/x.txt")), "dst", "{kind:?}");
            assert_eq!(names(&d.join("dst")), ["x.txt"], "{kind:?}");
            for n in ["1", "2"] {
                assert_eq!((read(d.join(n).join("x.txt")), read(d.join(n).join("F/y.txt"))), (n.into(), n.into()), "{kind:?}");
            }
            done(&d);
        }
    }

    #[test]
    fn undo_goes_on_when_an_old_item_is_gone_from_the_bin() {
        let d = tmp("goneold");
        let (a, dst) = clash(&d, "dst", "a.txt");
        fs::write(d.join("src/c.txt"), "c").unwrap();
        let p = run_answering(OpKind::Move, vec![a.clone(), d.join("src/c.txt")], dst.clone(), Conflict::Replace);
        bin::purge(&d);
        let e = Undo::for_job(&p).unwrap().apply().unwrap_err().to_string();
        assert!(e.contains("isn't in the Recycle Bin"), "{e}");
        assert_eq!((read(a), read(d.join("src/c.txt"))), ("new".into(), "c".into()));
        assert!(names(&dst).is_empty());
        done(&d);
    }

    /// A full copy of an online-only file isn't "offline"; hidden and
    /// read-only do carry over.
    #[cfg(windows)]
    #[test]
    fn copies_keep_only_the_attributes_that_travel() {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_FLAGS_AND_ATTRIBUTES};
        let d = tmp("attrs");
        let (src, dst) = (d.join("a.txt"), d.join("out"));
        fs::create_dir_all(&dst).unwrap();
        fs::write(&src, "x").unwrap();
        // read-only + hidden + offline
        unsafe { SetFileAttributesW(&windows::core::HSTRING::from(src.as_path()), FILE_FLAGS_AND_ATTRIBUTES(0x1 | 0x2 | 0x1000)) }.unwrap();
        let p = start(OpKind::Copy, vec![src.clone()], Some(dst.clone()));
        finish(&p);
        let copy = dst.join("a.txt");
        let got = fs::metadata(&copy).unwrap().file_attributes();
        assert_eq!(got & (0x1 | 0x2 | 0x1000), 0x1 | 0x2, "{got:#x}");
        for f in [&src, &copy] {
            unsafe { SetFileAttributesW(&windows::core::HSTRING::from(f.as_path()), FILE_FLAGS_AND_ATTRIBUTES(0x80)) }.unwrap();
        }
        done(&d);
    }

    #[cfg(windows)]
    #[test]
    fn long_paths_get_the_long_form() {
        let long = "x".repeat(250);
        assert_eq!(any_length(Path::new(r"C:\a\b.txt")), Path::new(r"C:\a\b.txt"));
        assert_eq!(any_length(Path::new(&format!(r"C:\{long}"))), Path::new(&format!(r"\\?\C:\{long}")));
        assert_eq!(any_length(Path::new(&format!(r"\\srv\share\{long}"))), Path::new(&format!(r"\\?\UNC\srv\share\{long}")));
        assert_eq!(any_length(Path::new(&format!(r"\\?\C:\{long}"))), Path::new(&format!(r"\\?\C:\{long}")));
    }

    #[test]
    fn a_link_never_replaces_the_file_it_points_to() {
        let d = tmp("selflink");
        let (src_dir, dst) = (d.join("src"), d.join("dst"));
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst).unwrap();
        let target = dst.join("a.txt");
        fs::write(&target, "keep me").unwrap();
        let link = src_dir.join("a.txt");
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&target, &link);
        #[cfg(not(windows))]
        let made = std::os::unix::fs::symlink(&target, &link);
        if made.is_ok() {
            assert!(is_link_to(&link, &target) && !is_link_to(&target, &target));
            let p = start(OpKind::Copy, vec![link], Some(dst.clone()));
            while p.pending_conflict().is_none() {
                std::thread::yield_now();
            }
            p.answer(Conflict::Replace, false);
            finish(&p);
            assert_eq!(read(target), "keep me");
            assert_eq!(p.errors.lock().unwrap().len(), 1);
        }
        done(&d);
    }

    #[test]
    fn cancelling_while_asked_leaves_everything() {
        let d = tmp("cancelask");
        let (src, dst) = clash(&d, "dst", "toobig.txt");
        let p = start(OpKind::Move, vec![src.clone()], Some(dst.clone()));
        while p.pending_conflict().is_none() {
            std::thread::yield_now();
        }
        p.answer(Conflict::Replace, false);
        while !p.replace_is_permanent() {
            std::thread::yield_now();
        }
        p.request_cancel();
        finish(&p);
        assert_eq!((read(src), read(dst.join("toobig.txt"))), ("new".into(), "old".into()));
        assert_eq!(names(&dst), ["toobig.txt"]);
        done(&d);
    }

    /// Only looks at the drive; nothing goes to the Recycle Bin.
    #[cfg(windows)]
    #[test]
    fn network_paths_have_no_recycle_bin() {
        assert_eq!(without_verbatim(Path::new(r"\\?\UNC\server\share\x")), Path::new(r"\\server\share\x"));
        assert_eq!(without_verbatim(Path::new(r"\\?\C:\x")), Path::new(r"C:\x"));
        let _ = has_recycle_bin(&std::env::temp_dir()); // depends on this PC's settings
    }
}
