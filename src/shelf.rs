//! Shelves: several folders, and single files put there by hand, in one
//! view. Nothing moves on disk. The files are labelled with a tag in the
//! store shared with scrub (labels.rs), which knows a file by its content, so
//! they stay on the shelf when they're renamed or moved.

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
    /// The tag of the files put here by hand, once there are any.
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

    /// The folders without those inside another one (searching goes below
    /// each, and would find those files twice).
    pub fn search_roots(&self) -> Vec<PathBuf> {
        let inside = |f: &PathBuf| f.ancestors().skip(1).any(|a| self.holds(a));
        self.folders.iter().filter(|f| !inside(f)).cloned().collect()
    }
}

/// Gives every shelf its own number (a hand-edited file may have none, or one twice).
pub fn number(shelves: &mut [Shelf]) {
    let mut next = shelves.iter().map(|s| s.id).max().unwrap_or(0).saturating_add(1);
    let mut seen = std::collections::HashSet::new();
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

/// Files put on the shelf by hand that are on this PC now.
fn labelled(tag: &str) -> Result<Vec<PathBuf>, String> {
    let db = Labels::open_read_only(&crate::labels::db_path()).map_err(|e| format!("{e:#}"))?;
    let Some(db) = db else { return Ok(Vec::new()) };
    let _ = db.set_busy_timeout(2000);
    Ok(db.find_tag(tag).map(|t| db.files_with_tag(t.id)).unwrap_or_default())
}

/// Reads the shelf (on a worker). A folder that can't be read is named in the
/// listing's notes and the rest still shows. `late` runs if a slow folder
/// answers after all.
pub fn read(shelf: &Shelf, sort: Sort, prev: Option<&Fingerprint>, patience: Duration, late: impl Fn() + Clone + Send + 'static) -> Listing {
    read_with(shelf, sort, prev, patience, late, entries::list_dir, labelled)
}

fn read_with(
    shelf: &Shelf,
    sort: Sort,
    prev: Option<&Fingerprint>,
    patience: Duration,
    late: impl Fn() + Clone + Send + 'static,
    list: impl Fn(&Path) -> std::io::Result<Vec<Entry>> + Clone + Send + 'static,
    labelled: impl Fn(&str) -> Result<Vec<PathBuf>, String>,
) -> Listing {
    let (tx, rx) = channel();
    for (i, dir) in shelf.folders.iter().cloned().enumerate() {
        let (tx, late, list) = (tx.clone(), late.clone(), list.clone());
        std::thread::spawn(move || {
            let r = list(&dir);
            let ok = r.is_ok();
            // Nobody waiting any more: it was too slow. Read again, if there's something to read.
            if tx.send((i, r)).is_err() && ok {
                late();
            }
        });
    }
    drop(tx);
    let mut by_hand: Vec<Entry> = Vec::new();
    let mut notes = Vec::new();
    let mut all = Vec::new();
    let mut answered = vec![false; shelf.folders.len()];
    let until = Instant::now() + patience;
    while let Ok((i, r)) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
        answered[i] = true;
        match r {
            Ok(v) => all.extend(v),
            Err(e) => notes.push(format!("{}: {}", shelf.folders[i].display(), crate::tab::friendly_io(&e))),
        }
    }
    drop(rx);
    for (f, _) in shelf.folders.iter().zip(&answered).filter(|(_, a)| !**a) {
        notes.push(format!("{}: hasn't answered yet (drive or server asleep?)", f.display()));
    }
    if let Some(tag) = &shelf.tag {
        match labelled(tag) {
            // One that sits in a folder of the shelf is in the list already.
            Ok(v) => by_hand = v.iter().filter(|p| !p.parent().is_some_and(|d| shelf.holds(d))).filter_map(|p| Entry::from_path(p).ok()).collect(),
            Err(e) => notes.push(format!("Couldn't read the files put here by hand: {e}")),
        }
    }
    all.extend(by_hand.iter().cloned());
    entries::sort_entries(&mut all, sort);
    let key = PathBuf::from(format!("shelf:{}", shelf.id));
    let fingerprint = std::sync::Arc::new(Fingerprint::of(&key, &all));
    let diff = prev.filter(|p| p.dir == key).map(|p| p.diff(&fingerprint));
    Listing { entries: all, sort, fingerprint, diff, notes, by_hand }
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
    fn folders_and_labelled_files_show_together_once() {
        let d = dir("mix");
        let s = Shelf { id: 7, name: "S".into(), folders: vec![d.join("a"), d.join("b")], tag: Some("S".into()), ..Default::default() };
        let by_hand = vec![d.join("c/hand.txt"), d.join("b/two.txt"), d.join("c/gone.txt")];
        let l = read_with(&s, Sort::default(), None, PATIENCE, || {}, entries::list_dir, move |t| {
            assert_eq!(t, "S");
            Ok(by_hand.clone())
        });
        // The same name in two folders: both show. In a folder and labelled: once. Gone: not there.
        assert_eq!(names(&l), ["a/one.txt", "b/one.txt", "b/two.txt", "c/hand.txt"]);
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
