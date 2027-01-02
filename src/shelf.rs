//! Shelves: several folders, single files from anywhere, and the files with a
//! tag you choose, in one view. Nothing moves on disk. Files put on a shelf are
//! kept by path, and followed when trees renames or moves them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::entries::{self, Entry, Sort};
use crate::labels::{norm_path, Labels};
use crate::tab::{Fingerprint, Listing};

/// A folder that hasn't answered by then (a drive spinning up, a server
/// asleep) doesn't hold up the others; it's added when it does.
pub const PATIENCE: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shelf {
    /// Tells shelves apart when one is renamed (see [`number`]).
    pub id: u64,
    pub name: String,
    /// The folders whose contents show (not what's in their subfolders).
    pub folders: Vec<PathBuf>,
    /// Where pasted, dropped and new files go; the first folder unless chosen.
    pub save_to: Option<PathBuf>,
    /// Single files put here.
    pub files: Vec<PathBuf>,
    /// Files with this tag show too.
    pub tag: Option<String>,
}

fn same(a: &Path, b: &Path) -> bool {
    norm_path(a) == norm_path(b)
}

impl Shelf {
    pub fn target(&self) -> Option<&Path> {
        self.save_to.as_deref().filter(|s| self.holds(s)).or(self.folders.first().map(PathBuf::as_path))
    }

    /// `dir` is one of its folders.
    pub fn holds(&self, dir: &Path) -> bool {
        self.folders.iter().any(|f| same(f, dir))
    }

    /// Adds the folder; false when it was there already.
    pub fn add(&mut self, dir: &Path) -> bool {
        let new = !self.holds(dir);
        if new {
            self.folders.push(dir.to_path_buf());
        }
        new
    }

    pub fn remove(&mut self, dir: &Path) {
        self.folders.retain(|f| !same(f, dir));
        if self.save_to.as_deref().is_some_and(|s| same(s, dir)) {
            self.save_to = None;
        }
    }

    /// The file was put here itself (not only its folder).
    pub fn has_file(&self, p: &Path) -> bool {
        self.files.iter().any(|f| same(f, p))
    }

    pub fn add_file(&mut self, p: &Path) -> bool {
        let new = !self.has_file(p);
        if new {
            self.files.push(p.to_path_buf());
        }
        new
    }

    pub fn remove_file(&mut self, p: &Path) {
        self.files.retain(|f| !same(f, p));
    }

    fn list(&mut self, which: Which) -> &mut Vec<PathBuf> {
        match which {
            Which::Folders => &mut self.folders,
            Which::Files => &mut self.files,
        }
    }

    /// Everything on it, once each.
    fn tidy(&mut self) {
        for which in [Which::Folders, Which::Files] {
            let mut seen = HashSet::new();
            self.list(which).retain(|p| seen.insert(norm_path(p)));
        }
    }

    /// Something on it is on another computer.
    pub fn any_path(&self, f: impl Fn(&Path) -> bool) -> bool {
        self.folders.iter().chain(&self.files).any(|p| f(p))
    }

    /// The folders without those inside another one (searching goes below
    /// each, and would find those files twice).
    pub fn search_roots(&self) -> Vec<PathBuf> {
        let inside = |f: &PathBuf| f.ancestors().skip(1).any(|a| self.holds(a));
        self.folders.iter().filter(|f| !inside(f)).cloned().collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Which {
    Folders,
    Files,
}

/// A shelf's folder or file that went elsewhere, kept to undo it exactly.
#[derive(Clone, Debug)]
pub struct Change {
    /// The entry in the undo list it belongs to.
    undo: u64,
    shelf: u64,
    which: Which,
    old: PathBuf,
    new: PathBuf,
    /// The new place was on the shelf already.
    had: bool,
    /// New files were saved there.
    saves: bool,
}

impl Change {
    pub fn shelf(&self) -> u64 {
        self.shelf
    }
}

fn there(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

fn gone(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// A file or folder trees moved.
#[derive(Clone, Debug)]
pub struct Moved {
    pub from: PathBuf,
    pub to: PathBuf,
    /// Its contents went into a folder already there, each a `Moved` of its
    /// own. What else has such a name there is something different.
    pub merged: bool,
}

fn rebased(p: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let up = p.ancestors().position(|a| same(a, from))?;
    let parts: Vec<_> = p.components().collect();
    let mut new = to.to_path_buf();
    new.extend(&parts[parts.len() - up..]);
    Some(new)
}

/// What on the shelves went along with these, by what's on disk now: merging
/// folders can leave things behind, and those stay on the shelf. `later`:
/// paths (see `norm_path`) moved on again since, whose turn comes next.
pub fn went(shelves: &[Shelf], moves: &[Moved], later: &HashSet<String>) -> Vec<(PathBuf, PathBuf)> {
    let moves: HashMap<String, &Moved> = moves.iter().map(|m| (norm_path(&m.from), m)).collect();
    let mut seen = HashSet::new();
    let mut v = Vec::new();
    for p in shelves.iter().flat_map(|s| s.folders.iter().chain(&s.files)) {
        // The nearest: a file can move apart from its folder.
        let Some((up, m)) = p.ancestors().enumerate().find_map(|(up, a)| moves.get(&norm_path(a)).map(|m| (up, *m))) else { continue };
        if (m.merged && up > 0) || !seen.insert(norm_path(p)) {
            continue;
        }
        let Some(new) = rebased(p, &m.from, &m.to) else { continue };
        // "Photo" to "photo" is the same file.
        if same(p, &new) || (gone(p) && (there(&new) || new.ancestors().any(|a| later.contains(&norm_path(a))))) {
            v.push((p.clone(), new));
        }
    }
    v
}

/// Changes the shelves accordingly. What changed, for undoing it with `undo`.
pub fn follow(shelves: &mut [Shelf], moved: &[(PathBuf, PathBuf)], undo: u64) -> Vec<Change> {
    let moved: HashMap<String, &PathBuf> = moved.iter().map(|(old, new)| (norm_path(old), new)).collect();
    let mut changes = Vec::new();
    for s in shelves {
        let (id, before) = (s.id, s.clone());
        for which in [Which::Folders, Which::Files] {
            for p in s.list(which) {
                if let Some(&new) = moved.get(&norm_path(p)) {
                    let had = !same(p, new) && if which == Which::Folders { before.holds(new) } else { before.has_file(new) };
                    let saves = which == Which::Folders && before.save_to.as_deref().is_some_and(|d| same(d, p));
                    changes.push(Change { undo, shelf: id, which, saves, old: std::mem::replace(p, new.clone()), new: new.clone(), had });
                }
            }
        }
        if let Some(p) = &mut s.save_to {
            if let Some(&new) = moved.get(&norm_path(p)) {
                *p = new.clone();
            }
        }
        s.tidy();
    }
    changes
}

/// The changes of undo entry `undo` that `back` (what really moved back:
/// from, to) took back, and where to: the old name may be something else's by
/// now, and then it came back beside it under another one.
pub fn returned(changes: &[Change], undo: u64, back: &[(PathBuf, PathBuf)]) -> Vec<(Change, PathBuf)> {
    let mut by_from: HashMap<String, Vec<&PathBuf>> = HashMap::new();
    for (from, to) in back {
        by_from.entry(norm_path(from)).or_default().push(to);
    }
    let place = |c: &Change| -> Option<PathBuf> {
        let mut beside = None;
        // It, or a folder around it.
        for (up, a) in c.new.ancestors().enumerate() {
            let Some(was) = c.old.ancestors().nth(up) else { break };
            for to in by_from.get(&norm_path(a)).into_iter().flatten() {
                if same(was, to) {
                    return Some(c.old.clone());
                }
                if was.parent().zip(to.parent()).is_some_and(|(x, y)| same(x, y)) {
                    beside = beside.or_else(|| rebased(&c.new, a, to));
                }
            }
        }
        // Of a merged folder, something in it.
        let inside = || c.which == Which::Folders && back.iter().any(|(from, to)| rebased(from, &c.new, &c.old).is_some_and(|p| same(&p, to)));
        beside.or_else(|| inside().then(|| c.old.clone()))
    };
    changes.iter().filter(|c| c.undo == undo).filter_map(|c| place(c).filter(|p| there(p)).map(|p| (c.clone(), p))).collect()
}

/// Whether to wait long for a shelf's slow folders.
#[derive(Default)]
pub struct Slow(std::sync::atomic::AtomicBool);

impl Slow {
    /// For the next reading. Once a folder was slow, wait for it while the
    /// last list stays up: its files mustn't go and come back at every change.
    pub fn patience(&self) -> Duration {
        if self.0.load(std::sync::atomic::Ordering::SeqCst) { Duration::from_secs(60) } else { PATIENCE }
    }

    /// A folder answered after `waited` had run out. Whether to read again
    /// (not again and again).
    pub fn answered_late(&self, waited: Duration) -> bool {
        let first = waited <= PATIENCE;
        if first {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        first
    }

    /// A reading ended after `took`: awake again, or not answering at all.
    pub fn read(&self, patience: Duration, took: Duration) {
        if patience > PATIENCE && (took < PATIENCE || took >= patience) {
            self.0.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// Puts the shelves back as they were before these changes (see [`returned`]).
/// `log`: every change so far; the undone ones leave it.
pub fn unfollow(shelves: &mut [Shelf], back: &[(Change, PathBuf)], log: &mut Vec<Change>) -> Vec<u64> {
    let is = |a: &Change, b: &Change| a.undo == b.undo && a.shelf == b.shelf && a.which == b.which && a.old == b.old;
    log.retain(|c| !back.iter().any(|b| is(&b.0, c)));
    let mut ids = Vec::new();
    for s in shelves {
        for which in [Which::Folders, Which::Files] {
            let mine: Vec<&(Change, PathBuf)> = back.iter().filter(|(c, _)| c.shelf == s.id && c.which == which).collect();
            // Each goes before the place it went to, so they keep their order.
            for (n, (c, to)) in mine.iter().enumerate() {
                let id = s.id;
                let list = s.list(which);
                // Taken off since: it stays off.
                let Some(at) = list.iter().position(|p| same(p, &c.new)) else { continue };
                list.insert(at, to.clone());
                // The last of those that went there takes it away, unless
                // it was there before or some of them still are.
                let more = mine[n + 1..].iter().any(|(o, _)| same(&o.new, &c.new)) || log.iter().any(|o| o.undo == c.undo && o.shelf == id && o.which == which && same(&o.new, &c.new));
                if !more && !c.had {
                    let at = list.iter().rposition(|p| same(p, &c.new)).unwrap_or(at + 1);
                    list.remove(at);
                }
                if c.saves && s.save_to.as_deref().is_some_and(|p| same(p, &c.new)) {
                    s.save_to = Some(to.clone());
                }
                ids.push(s.id);
            }
        }
        s.tidy();
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Gives every shelf its own number (a hand-edited file may have none, or one
/// twice). By the clock, so that a removed shelf's number isn't used again.
pub fn number(shelves: &mut [Shelf]) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let mut next = shelves.iter().map(|s| s.id).max().unwrap_or(0).saturating_add(1).max(now);
    let mut seen = HashSet::new();
    for s in shelves {
        s.tidy();
        if s.id == 0 || !seen.insert(s.id) {
            s.id = next;
            next += 1;
        }
    }
}

/// A name no other shelf has: "Shelf", "Shelf 2"...
pub fn free_name(shelves: &[Shelf], want: &str) -> String {
    let taken = |n: &str| shelves.iter().any(|s| s.name.to_lowercase() == n.to_lowercase());
    (1..).map(|i| if i == 1 { want.to_string() } else { format!("{want} {i}") }).find(|n| !taken(n)).unwrap_or_default()
}

/// Paths carrying the tag. Those on other computers are left out: looking at
/// one sends the Windows sign-in there.
fn tagged(tag: &str) -> Result<Vec<PathBuf>, String> {
    let db = Labels::open_read_only(&crate::labels::db_path()).map_err(|e| format!("{e:#}"))?;
    let Some(db) = db else { return Err("there are no tags yet".into()) };
    let _ = db.set_busy_timeout(2000);
    let v = db.paths_tagged(tag).map_err(|e| format!("{e:#}"))?.ok_or("there's no tag with that name any more")?;
    Ok(v.into_iter().filter(|p| !p.to_string_lossy().replace('/', "\\").starts_with(r"\\")).filter_map(|p| crate::labels::real_path(&p)).collect())
}

/// The files put on it and those with its tag (for searching; on a worker).
pub fn single_files(shelf: &Shelf) -> Vec<Entry> {
    let by_tag = shelf.tag.as_deref().and_then(|t| tagged(t).ok()).unwrap_or_default();
    let mut seen = HashSet::new();
    shelf.files.iter().chain(&by_tag).filter(|p| seen.insert(norm_path(p))).filter_map(|p| Entry::from_path(p).ok()).collect()
}

/// Reads the shelf (on a worker). A folder that can't be read is named in the
/// listing's notes and the rest still shows. `late` runs if a slow folder
/// answers after all.
pub fn read(shelf: &Shelf, sort: Sort, prev: Option<&Fingerprint>, patience: Duration, late: impl Fn() + Clone + Send + 'static) -> Listing {
    read_with(shelf, sort, prev, patience, late, entries::list_dir, tagged)
}

/// One place to read from, on a thread of its own.
struct Source {
    name: String,
    /// The contents of a folder, rather than files of its own choosing.
    folder: bool,
    read: Box<dyn FnOnce() -> Result<Vec<Entry>, String> + Send>,
}

fn read_with(
    shelf: &Shelf,
    sort: Sort,
    prev: Option<&Fingerprint>,
    patience: Duration,
    late: impl Fn() + Clone + Send + 'static,
    list: impl Fn(&Path) -> std::io::Result<Vec<Entry>> + Clone + Send + 'static,
    tagged: impl Fn(&str) -> Result<Vec<PathBuf>, String> + Send + 'static,
) -> Listing {
    let mut sources: Vec<Source> = Vec::new();
    for dir in &shelf.folders {
        let (d, list) = (dir.clone(), list.clone());
        sources.push(Source { name: dir.display().to_string(), folder: true, read: Box::new(move || list(&d).map_err(|e| crate::tab::friendly_io(&e))) });
    }
    // Single files, a thread for each drive or server they're on.
    let mut by_drive: std::collections::BTreeMap<String, Vec<PathBuf>> = Default::default();
    for f in &shelf.files {
        by_drive.entry(drive_of(f)).or_default().push(f.clone());
    }
    let missing = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    for (drive, files) in by_drive {
        let missing = missing.clone();
        let read = move || {
            let found: Vec<Entry> = files.iter().filter_map(|p| Entry::from_path(p).ok()).collect();
            // Gone while its folder is there was deleted or renamed elsewhere. Folders gone too: say so.
            let (left, away): (Vec<PathBuf>, Vec<PathBuf>) = files.into_iter().filter(|p| !found.iter().any(|e| e.path == *p)).partition(|p| gone(p) && p.parent().is_some_and(Path::is_dir));
            missing.lock().unwrap().extend(left);
            let lost = away.len();
            if found.is_empty() && lost > 0 {
                return Err(format!("{lost} file{} put here can't be found", if lost == 1 { "" } else { "s" }));
            }
            Ok(found)
        };
        sources.push(Source { name: drive, folder: false, read: Box::new(read) });
    }
    if let Some(tag) = shelf.tag.clone() {
        sources.push(Source { name: format!("Tag {tag}"), folder: false, read: Box::new(move || Ok(tagged(&tag)?.iter().filter_map(|p| Entry::from_path(p).ok()).collect())) });
    }
    let (tx, rx) = channel();
    // An answer is either in time or too late, never lost in between.
    let closed = std::sync::Arc::new(std::sync::Mutex::new(false));
    let mut names = Vec::new();
    for (i, s) in sources.into_iter().enumerate() {
        names.push((s.name, s.folder));
        let (tx, late, closed) = (tx.clone(), late.clone(), closed.clone());
        std::thread::spawn(move || {
            let r = (s.read)();
            let ok = r.is_ok();
            let closed = closed.lock().unwrap();
            let too_late = *closed || tx.send((i, r)).is_err();
            drop(closed);
            // Read again, if there's something to read.
            if too_late && ok {
                late();
            }
        });
    }
    drop(tx);
    let mut singles: Vec<Entry> = Vec::new();
    let mut notes = Vec::new();
    let mut all = Vec::new();
    let mut answered = vec![false; names.len()];
    let until = Instant::now() + patience;
    let mut waiting = true;
    loop {
        let (i, r) = match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(a) => a,
            // What came until it's closed still counts.
            Err(_) if waiting => {
                *closed.lock().unwrap() = true;
                waiting = false;
                continue;
            }
            Err(_) => break,
        };
        answered[i] = true;
        match r {
            Ok(v) if names[i].1 => all.extend(v),
            Ok(v) => singles.extend(v),
            Err(e) => notes.push(format!("{}: {e}", names[i].0)),
        }
    }
    drop(rx);
    for (n, _) in names.iter().zip(&answered).filter(|(_, a)| !**a) {
        notes.push(format!("{}: hasn't answered yet (drive or server asleep?)", n.0));
    }
    // One that sits in a folder of the shelf is in the list already; one can be put here and tagged.
    let mut seen = HashSet::new();
    singles.retain(|e| !e.path.parent().is_some_and(|d| shelf.holds(d)) && seen.insert(norm_path(&e.path)));
    all.extend(singles.iter().cloned());
    entries::sort_entries(&mut all, sort);
    let key = PathBuf::from(format!("shelf:{}", shelf.id));
    let fingerprint = std::sync::Arc::new(Fingerprint::of(&key, &all));
    let diff = prev.filter(|p| p.dir == key).map(|p| p.diff(&fingerprint));
    let missing = std::mem::take(&mut *missing.lock().unwrap());
    Listing { entries: all, sort, fingerprint, diff, notes, missing }
}

/// What a path's first answer depends on: its drive, or its server and share.
pub fn drive_of(p: &Path) -> String {
    use std::path::Component;
    match p.components().next() {
        Some(Component::Prefix(x)) => x.as_os_str().to_string_lossy().to_lowercase(),
        _ => "/".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("trees-shelf-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for s in ["a", "b", "c"] {
            std::fs::create_dir_all(d.join(s)).unwrap();
        }
        for f in ["a/one.txt", "b/one.txt", "b/two.txt", "c/hand.txt", "c/other.txt"] {
            std::fs::write(d.join(f), f).unwrap();
        }
        d
    }

    fn names(l: &Listing) -> Vec<String> {
        let mut v: Vec<String> = l.entries.iter().map(|e| format!("{}/{}", e.path.parent().unwrap().file_name().unwrap().to_string_lossy(), e.name)).collect();
        v.sort();
        v
    }

    #[test]
    fn folders_files_and_a_tag_show_together_once() {
        let d = dir("mix");
        let s = Shelf { id: 7, name: "S".into(), folders: vec![d.join("a"), d.join("b")], tag: Some("T".into()), files: vec![d.join("c/hand.txt"), d.join("b/two.txt"), d.join("c/gone.txt")], ..Default::default() };
        let by_tag = vec![d.join("c/hand.txt"), d.join("c/other.txt")];
        let l = read_with(&s, Sort::default(), None, PATIENCE, || {}, entries::list_dir, move |t| {
            assert_eq!(t, "T");
            Ok(by_tag.clone())
        });
        // The same name in two folders: both show. Here twice over: once. Gone: not there.
        assert_eq!(names(&l), ["a/one.txt", "b/one.txt", "b/two.txt", "c/hand.txt", "c/other.txt"]);
        assert_eq!(l.missing, [d.join("c/gone.txt")]);
        assert!(l.notes.is_empty(), "{:?}", l.notes);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_missing_folder_is_named_and_the_rest_shows() {
        let d = dir("gone");
        let s = Shelf { folders: vec![d.join("nope"), d.join("a")], ..Default::default() };
        let l = read_with(&s, Sort::default(), None, PATIENCE, || {}, entries::list_dir, |_| unreachable!());
        assert_eq!(names(&l), ["a/one.txt"]);
        assert!(l.notes.len() == 1 && l.notes[0].contains("nope"), "{:?}", l.notes);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The slow one answers only once the shelf is there, so it can't have waited.
    #[test]
    fn a_slow_folder_doesnt_hold_up_the_rest_and_asks_again_when_it_answers() {
        let d = dir("slow");
        let s = Shelf { folders: vec![d.join("a"), d.join("b")], ..Default::default() };
        let (asked, was_asked) = channel();
        let (answer, gate) = channel::<()>();
        let gate = Arc::new(std::sync::Mutex::new(gate));
        let l = read_with(&s, Sort::default(), None, Duration::from_secs(3), move || asked.send(()).unwrap(), move |p: &Path| {
            if p.ends_with("b") {
                gate.lock().unwrap().recv().unwrap();
            }
            entries::list_dir(p)
        }, |_| unreachable!());
        assert_eq!(names(&l), ["a/one.txt"]);
        assert!(l.notes.len() == 1 && l.notes[0].contains("hasn't answered"), "{:?}", l.notes);
        assert!(was_asked.try_recv().is_err(), "nothing to read again yet");
        answer.send(()).unwrap();
        was_asked.recv_timeout(Duration::from_secs(60)).expect("read again");
        assert!(was_asked.recv().is_err(), "only once");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A folder that answers just as the wait ends: it shows, or it's read
    /// again. Not neither.
    #[test]
    fn an_answer_at_the_last_moment_isnt_lost() {
        let d = dir("moment");
        let s = Shelf { folders: vec![d.join("a")], ..Default::default() };
        let (mut shown, mut again) = (0, 0);
        // Later after one that was in time, sooner after one that wasn't: that
        // keeps it at the moment the wait ends, on any computer. In big steps
        // while that's far away.
        let (mut after, mut step, mut same, mut was_shown) = (1_000_000u64, 3_000, 0, true);
        for i in 0..4000 {
            let (asked, was_asked) = channel();
            let until = Instant::now() + Duration::from_nanos(after);
            let l = read_with(&s, Sort::default(), None, Duration::from_millis(1), move || asked.send(()).unwrap(), move |p: &Path| {
                let v = entries::list_dir(p);
                while Instant::now() < until {
                    std::hint::spin_loop();
                }
                v
            }, |_| unreachable!());
            if l.entries.is_empty() {
                was_asked.recv_timeout(Duration::from_secs(60)).unwrap_or_else(|_| panic!("lost at {i}, after {shown} shown and {again} read again"));
                again += 1;
            } else {
                assert!(l.notes.is_empty() && was_asked.recv().is_err(), "both, at {i}");
                shown += 1;
            }
            let now_shown = !l.entries.is_empty();
            same = if now_shown == was_shown { same + 1 } else { 0 };
            step = if same > 8 { (step * 2).min(1_000_000) } else { (step / 2).max(3_000) };
            after = if now_shown { after + step } else { after.saturating_sub(step) };
            was_shown = now_shown;
        }
        assert!(shown > 100 && again > 100, "hardly ever close: {shown} {again}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Moves things on disk, and the shelves after them.
    fn mv(shelves: &mut [Shelf], log: &mut Vec<Change>, undo: u64, disk: &[(PathBuf, PathBuf)], pairs: &[(PathBuf, PathBuf)], merged: bool) {
        for (a, b) in disk {
            std::fs::rename(a, b).unwrap();
        }
        // The last is the folder, when merging.
        let moves: Vec<Moved> = pairs.iter().enumerate().map(|(i, (from, to))| Moved { from: from.clone(), to: to.clone(), merged: merged && i + 1 == pairs.len() }).collect();
        let w = went(shelves, &moves, &HashSet::new());
        log.extend(follow(shelves, &w, undo));
    }

    #[test]
    fn what_trees_moves_is_followed_and_comes_back() {
        let d = dir("follow");
        let was = Shelf { id: 1, folders: vec![d.join("a"), d.join("b")], save_to: Some(d.join("a")), files: vec![d.join("a/one.txt"), d.join("c/hand.txt")], ..Default::default() };
        let (mut s, mut log) = (vec![was.clone()], Vec::new());
        // A folder, and a file in another by name.
        let m = [(d.join("a"), d.join("new")), (d.join("c/hand.txt"), d.join("c/z.txt"))];
        mv(&mut s, &mut log, 5, &m, &m, false);
        assert_eq!(s[0].folders, [d.join("new"), d.join("b")]);
        assert_eq!(s[0].save_to, Some(d.join("new")));
        assert_eq!(s[0].files, [d.join("new/one.txt"), d.join("c/z.txt")]);
        // Only the folder comes back (the other couldn't): only that changes.
        std::fs::rename(d.join("new"), d.join("a")).unwrap();
        let back = returned(&log, 5, &[(d.join("new"), d.join("a"))]);
        assert_eq!(unfollow(&mut s, &back, &mut log), [1]);
        assert_eq!((s[0].folders.clone(), s[0].save_to.clone()), (was.folders.clone(), was.save_to.clone()));
        assert_eq!(s[0].files, [d.join("a/one.txt"), d.join("c/z.txt")]);
        // Something else took the old name, so the undo moved nothing.
        std::fs::write(d.join("c/hand.txt"), "other").unwrap();
        assert!(returned(&log, 5, &[]).is_empty());
        std::fs::rename(d.join("c/z.txt"), d.join("c/hand.txt")).unwrap();
        let hand = [(d.join("c/z.txt"), d.join("c/hand.txt"))];
        let back = returned(&log, 5, &hand);
        unfollow(&mut s, &back, &mut log);
        assert!(s[0] == was && log.is_empty(), "{s:?}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn what_a_merge_leaves_behind_stays_on_the_shelf() {
        let d = dir("merge");
        // a goes into b, where a file of the same name is kept.
        std::fs::write(d.join("a/extra.txt"), "x").unwrap();
        let was = Shelf { id: 1, folders: vec![d.join("a"), d.join("b")], files: vec![d.join("a/one.txt"), d.join("a/extra.txt")], ..Default::default() };
        let (mut s, mut log) = (vec![was.clone()], Vec::new());
        let file = (d.join("a/extra.txt"), d.join("b/extra.txt"));
        let pairs = [file.clone(), (d.join("a"), d.join("b"))];
        mv(&mut s, &mut log, 1, &[file.clone()], &pairs, true);
        assert_eq!(s[0].folders, was.folders);
        assert_eq!(s[0].files, [d.join("a/one.txt"), d.join("b/extra.txt")]);
        // Now all of it goes: b is on the shelf already, and shows once.
        std::fs::remove_file(d.join("b/one.txt")).unwrap();
        let one = (d.join("a/one.txt"), d.join("b/one.txt"));
        mv(&mut s, &mut log, 2, &[one.clone()], &[one.clone()], false);
        std::fs::remove_dir(d.join("a")).unwrap();
        mv(&mut s, &mut log, 2, &[], &[(d.join("a"), d.join("b"))], true);
        assert_eq!(s[0].folders, [d.join("b")]);
        assert_eq!(s[0].files, [d.join("b/one.txt"), d.join("b/extra.txt")]);
        // Undone: a is there again, and b stays.
        std::fs::create_dir(d.join("a")).unwrap();
        std::fs::rename(d.join("b/one.txt"), d.join("a/one.txt")).unwrap();
        let back = returned(&log, 2, &[(one.1, one.0)]);
        unfollow(&mut s, &back, &mut log);
        assert_eq!(s[0].folders, was.folders);
        assert_eq!(s[0].files, [d.join("a/one.txt"), d.join("b/extra.txt")]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_replaced_name_that_was_taken_again_isnt_mixed_up() {
        let d = dir("replace");
        // a/one replaced b/one; something new took the name a/one; undone.
        for had in [false, true] {
            let (a, b, beside) = (d.join("a/one.txt"), d.join("b/one.txt"), d.join("a/one (2).txt"));
            let mut files = vec![a.clone()];
            files.extend(had.then(|| b.clone()));
            let mut s = vec![Shelf { id: 1, files, ..Default::default() }];
            let mut log = follow(&mut s, &[(a.clone(), b.clone())], 1);
            assert_eq!(s[0].files, [b.clone()]);
            std::fs::write(&beside, "the moved one").unwrap();
            let back = returned(&log, 1, &[(b.clone(), beside.clone())]);
            unfollow(&mut s, &back, &mut log);
            // b/one is the old one again: here only if it was before.
            let want = if had { vec![beside, b] } else { vec![beside] };
            assert_eq!(s[0].files, want);
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_always_slow_shelf_is_read_twice_and_no_more() {
        let s = Slow::default();
        // 5 s each time: given up on, then waited for, and then it's there.
        let first = s.patience();
        assert_eq!(first, PATIENCE);
        s.read(first, first);
        assert!(s.answered_late(first));
        let second = s.patience();
        assert!(second > Duration::from_secs(5));
        s.read(second, Duration::from_secs(5));
        assert_eq!(s.patience(), second, "still slow: the next change waits too");
        // Longer than that: no third reading.
        s.read(second, second);
        assert!(!s.answered_late(second));
        assert_eq!(s.patience(), PATIENCE);
    }

    #[test]
    fn a_deleted_file_isnt_taken_for_one_of_that_name_elsewhere() {
        let d = dir("taken");
        // a was merged into b; the shelf's own a/two.txt was long gone.
        let s = [Shelf { files: vec![d.join("a/two.txt")], ..Default::default() }];
        std::fs::remove_dir_all(d.join("a")).unwrap();
        let m = |merged| [Moved { from: d.join("a"), to: d.join("b"), merged }];
        assert!(went(&s, &m(true), &HashSet::new()).is_empty());
        assert_eq!(went(&s, &m(false), &HashSet::new()).len(), 1);
        // Moved on again before anyone looked: the next step finds it.
        let on = [Moved { from: d.join("a"), to: d.join("mid"), merged: false }];
        assert!(went(&s, &on, &HashSet::new()).is_empty());
        assert_eq!(went(&s, &on, &HashSet::from([norm_path(&d.join("mid"))])), [(d.join("a/two.txt"), d.join("mid/two.txt"))]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn two_that_went_to_one_name_come_back_as_two() {
        let d = dir("two");
        let was = Shelf { id: 1, files: vec![d.join("a/one.txt"), d.join("b/one.txt"), d.join("c/hand.txt")], ..Default::default() };
        let (mut s, mut log) = (vec![was.clone()], Vec::new());
        let to = d.join("c/one.txt");
        let m = [(d.join("a/one.txt"), to.clone()), (d.join("b/one.txt"), to.clone())];
        mv(&mut s, &mut log, 1, &m, &m, false);
        assert_eq!(s[0].files, [to.clone(), d.join("c/hand.txt")]);
        for f in ["a/one.txt", "b/one.txt"] {
            std::fs::write(d.join(f), "x").unwrap();
        }
        std::fs::remove_file(&to).unwrap();
        let back = returned(&log, 1, &[(to.clone(), d.join("a/one.txt")), (to.clone(), d.join("b/one.txt"))]);
        unfollow(&mut s, &back, &mut log);
        assert_eq!(s[0].files, was.files);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn files_whose_drive_is_gone_are_noted() {
        let d = dir("lost");
        let s = Shelf { files: vec![d.join("unplugged/x.txt"), d.join("unplugged/y.txt")], ..Default::default() };
        let l = read_with(&s, Sort::default(), None, PATIENCE, || {}, entries::list_dir, |_| unreachable!());
        assert!(l.entries.is_empty() && l.notes.len() == 1 && l.notes[0].contains("2 files"), "{:?}", l.notes);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn saving_goes_to_the_chosen_folder_while_its_there() {
        let (a, b) = (std::env::temp_dir().join("sa"), std::env::temp_dir().join("sb"));
        let mut s = Shelf::default();
        assert_eq!(s.target(), None);
        assert!(s.add(&a) && s.add(&b) && !s.add(&a));
        assert_eq!(s.target(), Some(a.as_path()));
        s.save_to = Some(b.clone());
        assert_eq!(s.target(), Some(b.as_path()));
        s.remove(&b);
        assert_eq!((s.target(), &s.save_to), (Some(a.as_path()), &None));
    }

    #[test]
    fn names_numbers_and_search_roots() {
        let mut v = vec![Shelf { id: 3, name: "Shelf".into(), ..Default::default() }, Shelf::default(), Shelf { id: 3, ..Default::default() }];
        number(&mut v);
        let ids: std::collections::HashSet<u64> = v.iter().map(|s| s.id).collect();
        assert!(ids.len() == 3 && !ids.contains(&0) && v[0].id == 3);
        assert_eq!(free_name(&v, "shelf"), "shelf 2");
        let base = std::env::temp_dir().join("sr");
        let s = Shelf { folders: vec![base.join("x/y"), base.join("x"), base.join("xy")], ..Default::default() };
        assert_eq!(s.search_roots(), [base.join("x"), base.join("xy")]);
    }
}
