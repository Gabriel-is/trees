//! Copy, move, recycle and delete, on a background thread with progress,
//! cancel, Explorer-style conflict questions, and undo.

use std::fs;
use std::io::{Read, Write};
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
}

impl OpKind {
    pub fn verb(self) -> &'static str {
        match self {
            OpKind::Copy => "Copying",
            OpKind::Move => "Moving",
            OpKind::Recycle => "Moving to Recycle Bin",
            OpKind::Delete => "Deleting",
        }
    }
}

/// What to do when the destination already has an item of that name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    Replace,
    Skip,
    KeepBoth,
}

#[derive(Default)]
struct Ask {
    /// The clash waiting for an answer: (source, existing destination).
    pending: Option<(PathBuf, PathBuf)>,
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
    /// Items that "Replace" sent to the Recycle Bin, so undo can bring them back.
    pub replaced: Mutex<Vec<PathBuf>>,
    /// Existing folders that "Replace" merged into (left out of undo).
    merged: Mutex<Vec<PathBuf>>,
    ask: Mutex<Ask>,
    cv: Condvar,
    pub started: std::time::Instant,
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
            replaced: Mutex::new(Vec::new()),
            merged: Mutex::new(Vec::new()),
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

    fn resolve(&self, src: &Path, dst: &Path) -> Conflict {
        let mut a = self.ask.lock().unwrap();
        if let Some(c) = a.always {
            return c;
        }
        a.pending = Some((src.to_path_buf(), dst.to_path_buf()));
        a.answer = None;
        while a.answer.is_none() {
            a = self.cv.wait(a).unwrap();
        }
        let (c, all) = a.answer.take().unwrap();
        a.pending = None;
        if all {
            a.always = Some(c);
        }
        c
    }

    fn error(&self, e: impl std::fmt::Display) {
        self.errors.lock().unwrap().push(e.to_string());
    }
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
        .spawn(move || {
            run(&job, kind, &sources, dest.as_deref());
            job.finished.store(true, Ordering::Release);
        })
        .expect("spawn file op");
    p
}

fn run(p: &Progress, kind: OpKind, sources: &[PathBuf], dest: Option<&Path>) {
    match kind {
        OpKind::Recycle => {
            p.total_items.store(sources.len() as u64, Ordering::Relaxed);
            // One call for the batch: on Windows that's one shell operation,
            // so Explorer's "Undo delete" and the Recycle Bin see it together.
            *p.current.lock().unwrap() = format!("{} items", sources.len());
            match bin::delete_all(sources) {
                Ok(()) => {
                    p.done_items.store(sources.len() as u64, Ordering::Relaxed);
                    p.done.lock().unwrap().extend(sources.iter().map(|s| (s.clone(), PathBuf::new())));
                }
                Err(e) => p.error(format!("Couldn't move to the Recycle Bin: {e}")),
            }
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
        }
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

fn transfer(p: &Progress, kind: OpKind, src: &Path, dest_dir: &Path) -> Result<()> {
    let name = src.file_name().context("no file name")?;
    if kind == OpKind::Move && src.parent() == Some(dest_dir) {
        return Ok(()); // moving onto itself: nothing to do
    }
    if src.is_dir() && is_within(dest_dir, src) {
        bail!("the destination folder is inside the folder being {}", if kind == OpKind::Move { "moved" } else { "copied" });
    }
    let mut target = dest_dir.join(name);
    if target.exists() {
        let same_place = src.parent() == Some(dest_dir);
        let choice = if same_place { Conflict::KeepBoth } else { p.resolve(src, &target) };
        match choice {
            Conflict::Skip => {
                p.done_bytes.fetch_add(tree_size(src), Ordering::Relaxed);
                return Ok(());
            }
            Conflict::KeepBoth => target = unique_name(dest_dir, &name.to_string_lossy()),
            Conflict::Replace => {
                if target.is_dir() && src.is_dir() {
                    // Merge folders, as Explorer does: recurse with the same rules.
                    return merge_dir(p, kind, src, &target);
                }
                if target.is_dir() != src.is_dir() {
                    // Explorer refuses this too: a file must never wipe out a
                    // whole folder tree (or the other way round).
                    bail!(
                        "can't replace a {} with a {} of the same name; rename one of them first",
                        if target.is_dir() { "folder" } else { "file" },
                        if src.is_dir() { "folder" } else { "file" }
                    );
                }
                return replace(p, kind, src, dest_dir, &target);
            }
        }
    }
    *p.current.lock().unwrap() = display_name(src);
    if kind == OpKind::Move && fs::rename(src, &target).is_ok() {
        p.done_bytes.fetch_add(tree_size(&target), Ordering::Relaxed);
        p.done.lock().unwrap().push((src.to_path_buf(), target));
        return Ok(());
    }
    // Copy (or a move across drives: copy, then remove the original).
    copy_new(p, src, &target)?;
    if p.cancelled() {
        // Don't leave a half-copied file looking finished.
        let _ = if target.is_dir() { fs::remove_dir_all(&target) } else { fs::remove_file(&target) };
        return Ok(());
    }
    if kind == OpKind::Move {
        if src.is_dir() {
            fs::remove_dir_all(src)?;
        } else {
            fs::remove_file(src)?;
        }
    }
    p.done.lock().unwrap().push((src.to_path_buf(), target));
    Ok(())
}

/// Remove a staging copy trees made itself (never a user's item).
fn remove_staged(path: &Path) {
    let _ = if fs::symlink_metadata(path).map(|m| m.is_dir()).unwrap_or(false) { fs::remove_dir_all(path) } else { fs::remove_file(path) };
}

/// "Replace" on a clash: put the new item next to the old one under a
/// staging name first, then send the old one to the Recycle Bin (never a
/// hard delete), then rename the new one into place. If any step fails the
/// old item is still there (or in the Recycle Bin, where undo finds it).
fn replace(p: &Progress, kind: OpKind, src: &Path, dest_dir: &Path, target: &Path) -> Result<()> {
    let name = target.file_name().context("no file name")?.to_string_lossy().into_owned();
    let stage = unique_name(dest_dir, &format!(".{name}.trees-replace"));
    *p.current.lock().unwrap() = display_name(src);
    let renamed = kind == OpKind::Move && fs::rename(src, &stage).is_ok();
    if !renamed {
        copy_new(p, src, &stage)?;
        if p.cancelled() {
            remove_staged(&stage);
            return Ok(());
        }
    }
    if let Err(e) = bin::delete(target) {
        // Put things back the way they were; the old item is untouched.
        if renamed {
            let _ = fs::rename(&stage, src);
        } else {
            remove_staged(&stage);
        }
        bail!("couldn't move the existing {name} to the Recycle Bin, so it was left as it was ({e})");
    }
    p.replaced.lock().unwrap().push(target.to_path_buf());
    if let Err(e) = fs::rename(&stage, target) {
        bail!("the old {name} is in the Recycle Bin, but the new one couldn't take its name; it's at {} ({e})", stage.display());
    }
    if renamed {
        p.done_bytes.fetch_add(tree_size(target), Ordering::Relaxed);
    } else if kind == OpKind::Move {
        if src.is_dir() {
            fs::remove_dir_all(src)?;
        } else {
            fs::remove_file(src)?;
        }
    }
    p.done.lock().unwrap().push((src.to_path_buf(), target.to_path_buf()));
    Ok(())
}

fn merge_dir(p: &Progress, kind: OpKind, src: &Path, target: &Path) -> Result<()> {
    for e in fs::read_dir(src)? {
        if p.cancelled() {
            break;
        }
        let e = e?;
        if let Err(err) = transfer(p, kind, &e.path(), target) {
            p.error(format!("{}: {err:#}", e.path().display()));
        }
    }
    if kind == OpKind::Move {
        let _ = fs::remove_dir(src); // only if it's now empty
    }
    p.done.lock().unwrap().push((src.to_path_buf(), target.to_path_buf()));
    // The folder was there before: undo handles what went into it item by
    // item and must never take the whole (pre-existing) folder away.
    p.merged.lock().unwrap().push(target.to_path_buf());
    Ok(())
}

/// Copies `src` to a new `dst` (nothing may be there yet). Every folder and
/// file is created new, never into or over something already there, so if
/// the copy fails halfway everything at `dst` is ours and is removed: a half
/// copy never stays behind looking finished (review D2). The original is
/// untouched either way.
fn copy_new(p: &Progress, src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if !meta.is_dir() {
        return copy_file(p, src, dst, &meta); // removes its own partial file
    }
    // Fails if anything is at `dst` (then there's nothing of ours to clean).
    fs::create_dir(dst).with_context(|| format!("can't create {}", dst.display()))?;
    let r = (|| -> Result<()> {
        for e in fs::read_dir(src)? {
            if p.cancelled() {
                return Ok(());
            }
            let e = e?;
            copy_tree(p, &e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    })();
    if r.is_err() {
        remove_staged(dst);
    }
    r
}

/// The recursive part of `copy_new`: `dst` is inside a folder it created.
fn copy_tree(p: &Progress, src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.is_dir() {
        fs::create_dir(dst).with_context(|| format!("can't create {}", dst.display()))?;
        for e in fs::read_dir(src)? {
            if p.cancelled() {
                return Ok(());
            }
            let e = e?;
            copy_tree(p, &e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        copy_file(p, src, dst, &meta)
    }
}

/// Chunked copy so progress moves and cancel works inside big files. The
/// copy is created new (a file that appeared at `dst` since the check is
/// never truncated), and a copy that fails halfway is removed, not left
/// under the real name looking finished (review D2).
fn copy_file(p: &Progress, src: &Path, dst: &Path, meta: &fs::Metadata) -> Result<()> {
    *p.current.lock().unwrap() = display_name(src);
    let mut from = fs::File::open(src)?;
    let mut to = fs::OpenOptions::new().write(true).create_new(true).open(dst).with_context(|| format!("can't create {}", dst.display()))?;
    let mut buf = vec![0u8; 1 << 20];
    let copied = (|| -> Result<bool> {
        loop {
            if p.cancelled() {
                return Ok(false);
            }
            let n = from.read(&mut buf)?;
            if n == 0 {
                return Ok(true);
            }
            to.write_all(&buf[..n])?;
            p.done_bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
    })();
    match copied {
        Ok(true) => {}
        Ok(false) => {
            drop(to);
            let _ = fs::remove_file(dst);
            return Ok(());
        }
        Err(e) => {
            drop(to);
            let _ = fs::remove_file(dst); // ours: created new above
            return Err(e);
        }
    }
    // Keep the original's dates and read-only flag, as Explorer does.
    if let Ok(m) = meta.modified() {
        let _ = to.set_modified(m);
    }
    drop(to);
    let _ = fs::set_permissions(dst, meta.permissions());
    Ok(())
}

// ---------------------------------------------------------------- undo

#[derive(Clone, Debug)]
pub enum Undo {
    Renamed { from: PathBuf, to: PathBuf },
    /// (original, where it went)
    Moved(Vec<(PathBuf, PathBuf)>),
    Copied(Vec<PathBuf>),
    Created(PathBuf),
    Recycled(Vec<PathBuf>),
    /// A copy or move that replaced items: undo it, then bring the replaced
    /// items back from the Recycle Bin.
    Replaced { undo: Box<Undo>, recycled: Vec<PathBuf> },
}

impl Undo {
    pub fn label(&self) -> String {
        match self {
            Undo::Renamed { to, .. } => format!("Undo rename of {}", display_name(to)),
            Undo::Moved(v) => format!("Undo move of {} item{}", v.len(), plural(v.len())),
            Undo::Copied(v) => format!("Undo copy of {} item{}", v.len(), plural(v.len())),
            Undo::Created(p) => format!("Undo new {}", display_name(p)),
            Undo::Recycled(v) => format!("Restore {} item{} from the Recycle Bin", v.len(), plural(v.len())),
            Undo::Replaced { undo, recycled } => format!("{} (and bring back {} replaced item{})", undo.label(), recycled.len(), plural(recycled.len())),
        }
    }

    /// The undo entry for a finished job, if it can be undone.
    pub fn for_job(p: &Progress) -> Option<Undo> {
        let merged = p.merged.lock().unwrap().clone();
        let done: Vec<_> = p.done.lock().unwrap().iter().filter(|(_, t)| !merged.contains(t)).cloned().collect();
        if done.is_empty() {
            return None;
        }
        let undo = match p.kind {
            OpKind::Move => Undo::Moved(done),
            OpKind::Copy => Undo::Copied(done.into_iter().map(|(_, t)| t).collect()),
            OpKind::Recycle => Undo::Recycled(done.into_iter().map(|(s, _)| s).collect()),
            OpKind::Delete => return None,
        };
        let recycled = p.replaced.lock().unwrap().clone();
        if recycled.is_empty() {
            Some(undo)
        } else {
            Some(Undo::Replaced { undo: Box::new(undo), recycled })
        }
    }

    pub fn apply(self) -> Result<()> {
        match self {
            Undo::Renamed { from, to } => {
                if from.exists() {
                    bail!("{} exists again", from.display());
                }
                fs::rename(to, from)?;
            }
            Undo::Moved(pairs) => {
                for (orig, now) in pairs.into_iter().rev() {
                    if !orig.exists() {
                        // A merge may have removed the (emptied) source folder.
                        if let Some(parent) = orig.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        if fs::rename(&now, &orig).is_err() {
                            let p = Progress::new(OpKind::Move);
                            copy_new(&p, &now, &orig)?;
                            if now.is_dir() { fs::remove_dir_all(&now)? } else { fs::remove_file(&now)? }
                        }
                    }
                }
            }
            // Undoing a copy recycles the copies rather than deleting them.
            Undo::Copied(paths) => bin::delete_all(paths.iter().filter(|p| p.exists()))?,
            Undo::Created(p) => bin::delete(&p)?,
            Undo::Recycled(paths) => restore_from_trash(&paths)?,
            Undo::Replaced { undo, recycled } => {
                // First take the new items away (that frees the names), then
                // put the old ones back where they were.
                // Pick the Recycle Bin entries now: undoing a copy recycles
                // the new items under the same paths, and those must not be
                // the ones that come back.
                let picks = bin::picks(&recycled)?;
                undo.apply()?;
                bin::restore(picks)?;
            }
        }
        Ok(())
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn restore_from_trash(paths: &[PathBuf]) -> Result<()> {
    bin::restore(bin::picks(paths)?)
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
            trash::delete_all(paths)?;
            Ok(())
        }

        pub fn delete(path: &Path) -> Result<()> {
            trash::delete(path)?;
            Ok(())
        }

        pub fn picks(paths: &[PathBuf]) -> Result<Vec<Pick>> {
            super::super::trash_picks(paths)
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
            for p in paths {
                delete(p.as_ref())?;
            }
            Ok(())
        }

        pub fn delete(path: &Path) -> Result<()> {
            if fs::symlink_metadata(path).is_err() {
                bail!("{} doesn't exist", path.display());
            }
            fs::create_dir_all(store())?;
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let stored = store().join(seq.to_string());
            fs::rename(path, &stored)?;
            BIN.lock().unwrap().push(Pick { orig: path.to_path_buf(), stored, seq });
            Ok(())
        }

        pub fn picks(paths: &[PathBuf]) -> Result<Vec<Pick>> {
            let bin = BIN.lock().unwrap();
            let picks: Vec<Pick> = paths.iter().filter_map(|p| bin.iter().filter(|it| it.orig == *p).max_by_key(|it| it.seq).cloned()).collect();
            if picks.is_empty() {
                bail!("those items aren't in the Recycle Bin anymore");
            }
            Ok(picks)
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
fn trash_picks(paths: &[PathBuf]) -> Result<Vec<TrashPick>> {
    let items = trash::os_limited::list()?;
    let mut picks = Vec::new();
    for p in paths {
        if let Some(it) = items
            .iter()
            .filter(|it| it.original_path() == *p)
            .max_by_key(|it| it.time_deleted)
        {
            picks.push(it.clone());
        }
    }
    if picks.is_empty() {
        bail!("those items aren't in the Recycle Bin anymore");
    }
    Ok(picks)
}

#[cfg(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android"))))]
fn restore_picks(picks: Vec<TrashPick>) -> Result<()> {
    trash::os_limited::restore_all(picks)?;
    Ok(())
}

#[cfg(not(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android")))))]
type TrashPick = ();

#[cfg(not(any(windows, all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android")))))]
fn trash_picks(_paths: &[PathBuf]) -> Result<Vec<TrashPick>> {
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
    let items = trash::os_limited::list()?;
    trash::os_limited::purge_all(items)?;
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
    let case_only = target.to_string_lossy().to_lowercase() == path.to_string_lossy().to_lowercase();
    if target.exists() && !case_only {
        bail!("There's already an item named {new_name} here.");
    }
    fs::rename(path, &target)?;
    Ok(target)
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
        assert_eq!(p.replaced.lock().unwrap().len(), 2);
        let u = Undo::for_job(&p).unwrap();
        assert!(matches!(u, Undo::Replaced { .. }), "{}", u.label());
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
        bin::restore(bin::picks(&[d.join("dst/c.txt")]).unwrap()).unwrap();
        assert_eq!(fs::read_to_string(d.join("dst/c.txt")).unwrap(), "copy me");
        assert!(bin::holding(&d).is_empty());
        assert!(bin::picks(&[d.join("nothing.txt")]).is_err());
        done(&d);
        assert!(bin::holding(&d).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_that_fails_halfway_leaves_nothing_behind() {
        use std::os::windows::fs::OpenOptionsExt;
        // Review D2: a failed copy used to leave the files copied so far, and
        // one cut-off file, under the real names.
        let d = tmp("halfcopy");
        fs::create_dir_all(d.join("src/F/inner")).unwrap();
        fs::write(d.join("src/F/a.bin"), vec![1u8; 300_000]).unwrap();
        fs::write(d.join("src/F/inner/b.txt"), "b").unwrap();
        fs::write(d.join("src/F/inner/z-locked.bin"), "locked").unwrap();
        fs::create_dir_all(d.join("dst")).unwrap();
        // Nobody else may open it while this handle is open: the copy can't read it.
        let lock = fs::OpenOptions::new().read(true).share_mode(0).open(d.join("src/F/inner/z-locked.bin")).unwrap();
        for kind in [OpKind::Copy, OpKind::Move] {
            let p = start(kind, vec![d.join("src/F")], Some(d.join("dst")));
            wait(&p);
            assert_eq!(p.errors.lock().unwrap().len(), 1, "{kind:?}");
            assert!(!d.join("dst/F").exists(), "{kind:?}: no half copy");
            assert_eq!(fs::read_dir(d.join("dst")).unwrap().count(), 0, "{kind:?}");
            // The original is all there.
            assert_eq!(fs::metadata(d.join("src/F/a.bin")).unwrap().len(), 300_000);
            assert!(d.join("src/F/inner/b.txt").exists());
        }
        drop(lock);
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
}
