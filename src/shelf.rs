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

    /// Files and folders went somewhere else (keys from [`moves`]): follow
    /// them, and what's inside them. False when nothing here was touched.
    pub fn follow(&mut self, moves: &HashMap<String, PathBuf>) -> bool {
        let mut any = false;
        for p in self.folders.iter_mut().chain(&mut self.files).chain(&mut self.save_to) {
            let to = p.ancestors().enumerate().find_map(|(up, a)| moves.get(&norm_path(a)).map(|to| (up, to)));
            if let Some((up, to)) = to {
                let parts: Vec<_> = p.components().collect();
                let mut now = to.clone();
                now.extend(&parts[parts.len() - up..]);
                *p = now;
                any = true;
            }
        }
        any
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

pub fn moves(pairs: impl IntoIterator<Item = (PathBuf, PathBuf)>) -> HashMap<String, PathBuf> {
    pairs.into_iter().map(|(from, to)| (norm_path(&from), to)).collect()
}

/// Gives every shelf its own number (a hand-edited file may have none, or one twice).
pub fn number(shelves: &mut [Shelf]) {
    let mut next = shelves.iter().map(|s| s.id).max().unwrap_or(0).saturating_add(1);
    let mut seen = HashSet::new();
    for s in shelves {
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
    for (drive, files) in by_drive {
        let read = move || {
            let found: Vec<Entry> = files.iter().filter_map(|p| Entry::from_path(p).ok()).collect();
            // Gone while its folder is there was deleted or renamed elsewhere. Folders gone too: say so.
            let lost = files.iter().filter(|p| !found.iter().any(|e| e.path == **p) && p.parent().is_some_and(|d| !d.exists())).count();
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
    let mut names = Vec::new();
    for (i, s) in sources.into_iter().enumerate() {
        names.push((s.name, s.folder));
        let (tx, late) = (tx.clone(), late.clone());
        std::thread::spawn(move || {
            let r = (s.read)();
            let ok = r.is_ok();
            // Nobody waiting any more: it was too slow. Read again, if there's something to read.
            if tx.send((i, r)).is_err() && ok {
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
    while let Ok((i, r)) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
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
    Listing { entries: all, sort, fingerprint, diff, notes, singles }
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
        assert_eq!(l.singles.len(), 2);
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

    #[test]
    fn a_slow_folder_doesnt_hold_up_the_rest_and_asks_again_when_it_answers() {
        let d = dir("slow");
        let s = Shelf { folders: vec![d.join("a"), d.join("b")], ..Default::default() };
        let asked = Arc::new(AtomicUsize::new(0));
        let n = asked.clone();
        let t = Instant::now();
        let l = read_with(&s, Sort::default(), None, Duration::from_millis(300), move || { n.fetch_add(1, Ordering::SeqCst); }, |p: &Path| {
            if p.ends_with("b") {
                std::thread::sleep(Duration::from_millis(900));
            }
            entries::list_dir(p)
        }, |_| unreachable!());
        assert!(t.elapsed() < Duration::from_millis(800), "waited {:?}", t.elapsed());
        assert_eq!(names(&l), ["a/one.txt"]);
        assert!(l.notes[0].contains("hasn't answered"), "{:?}", l.notes);
        std::thread::sleep(Duration::from_millis(1000));
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn what_trees_moves_is_followed() {
        let t = std::env::temp_dir().join("sf");
        let mut s = Shelf { folders: vec![t.join("a/in"), t.join("ab")], save_to: Some(t.join("a/in")), files: vec![t.join("a/x.txt"), t.join("y.txt")], ..Default::default() };
        // A folder above them, and a file by name. "ab" only starts like "a".
        assert!(s.follow(&moves([(t.join("a"), t.join("new")), (t.join("y.txt"), t.join("z.txt"))])));
        assert_eq!(s.folders, [t.join("new/in"), t.join("ab")]);
        assert_eq!(s.save_to, Some(t.join("new/in")));
        assert_eq!(s.files, [t.join("new/x.txt"), t.join("z.txt")]);
        assert!(!s.follow(&moves([(t.join("a"), t.join("b"))])));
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
