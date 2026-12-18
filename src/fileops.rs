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
            match trash::delete_all(sources) {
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
    copy_tree(p, src, &target)?;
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
        if let Err(e) = copy_tree(p, src, &stage) {
            remove_staged(&stage);
            return Err(e);
        }
        if p.cancelled() {
            remove_staged(&stage);
            return Ok(());
        }
    }
    if let Err(e) = trash::delete(target) {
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

fn copy_tree(p: &Progress, src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.is_dir() {
        fs::create_dir_all(dst)?;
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

/// Chunked copy so progress moves and cancel works inside big files.
fn copy_file(p: &Progress, src: &Path, dst: &Path, meta: &fs::Metadata) -> Result<()> {
    *p.current.lock().unwrap() = display_name(src);
    let mut from = fs::File::open(src)?;
    let mut to = fs::File::create(dst)?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if p.cancelled() {
            drop(to);
            let _ = fs::remove_file(dst);
            return Ok(());
        }
        let n = from.read(&mut buf)?;
        if n == 0 {
            break;
        }
        to.write_all(&buf[..n])?;
        p.done_bytes.fetch_add(n as u64, Ordering::Relaxed);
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
                            copy_tree(&p, &now, &orig)?;
                            if now.is_dir() { fs::remove_dir_all(&now)? } else { fs::remove_file(&now)? }
                        }
                    }
                }
            }
            // Undoing a copy recycles the copies rather than deleting them.
            Undo::Copied(paths) => trash::delete_all(paths.iter().filter(|p| p.exists()))?,
            Undo::Created(p) => trash::delete(p)?,
            Undo::Recycled(paths) => restore_from_trash(&paths)?,
            Undo::Replaced { undo, recycled } => {
                // First take the new items away (that frees the names), then
                // put the old ones back where they were.
                // Pick the Recycle Bin entries now: undoing a copy recycles
                // the new items under the same paths, and those must not be
                // the ones that come back.
                let picks = trash_picks(&recycled)?;
                undo.apply()?;
                restore_picks(picks)?;
            }
        }
        Ok(())
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn restore_from_trash(paths: &[PathBuf]) -> Result<()> {
    restore_picks(trash_picks(paths)?)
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
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn paste_into_same_folder_keeps_both() {
        let d = tmp("same");
        fs::write(d.join("x.txt"), "1").unwrap();
        let p = start(OpKind::Copy, vec![d.join("x.txt")], Some(d.clone()));
        wait(&p);
        assert!(d.join("x (2).txt").exists());
        fs::remove_dir_all(&d).unwrap();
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
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn refuses_copy_into_itself() {
        let d = tmp("self");
        fs::create_dir_all(d.join("a/b")).unwrap();
        let p = start(OpKind::Copy, vec![d.join("a")], Some(d.join("a/b")));
        wait(&p);
        assert_eq!(p.errors.lock().unwrap().len(), 1);
        assert!(!d.join("a/b/a").exists());
        fs::remove_dir_all(&d).unwrap();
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
        fs::remove_dir_all(&d).unwrap();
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
        fs::remove_dir_all(&d).unwrap();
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
        fs::remove_dir_all(&d).unwrap();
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
        fs::remove_dir_all(&d).unwrap();
    }
}
