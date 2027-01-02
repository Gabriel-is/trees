//! Tags, favourites and people from the toBe shared store (labels.rs), on
//! screen: the sidebar's Tags and People sections, the tag picker (right-click
//! → Tags…), and the chips under a file in the preview pane.
//!
//! scrub writes to the same `labels.db`. Every db query and every file hash runs
//! on one worker thread ([`worker`]): scrub can hold the write lock for seconds
//! and a hash read can wake a sleeping drive, so the UI thread only sends jobs and
//! drains replies. The worker re-reads the lists whenever `labels.db.changed`
//! moves (checked every 2 s, a single stat).

use super::*;
use crate::labels::{self, Labels, Tag};
use crate::search::LabelSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};

/// What the selected file carries, cached until the selection or the store changes.
#[derive(Clone)]
pub struct SelLabels {
    path: PathBuf,
    modified: Option<SystemTime>,
    /// The store generation this was read at (see `LabelsUi::gen`).
    gen: u64,
    pub tags: Vec<Tag>,
    pub people: Vec<String>,
    pub favorite: bool,
}

/// The tag picker: one popup for any number of files and folders.
pub struct Picker {
    pos: egui::Pos2,
    /// (path, content hash for files; None for folders, which are tagged by path)
    items: Vec<(PathBuf, Option<String>)>,
    /// tag id → how many of `items` carry it.
    have: HashMap<i64, usize>,
    favs: usize,
    new_name: String,
    focus_new: bool,
}

#[derive(Default)]
pub struct LabelsUi {
    /// A worker is running (the store may still fail to open; see `error`).
    started: bool,
    jobs: Option<Sender<Job>>,
    replies: Option<Receiver<Reply>>,
    /// The store opened (`Some(read_only)`), not yet / failed (`None`).
    open: Option<bool>,
    pub error: Option<String>,
    pub tags: Vec<(Tag, usize)>,
    pub people: Vec<(i64, String, usize)>,
    pub favs: usize,
    /// Bumped by every list reload, so cached chips know they're stale.
    gen: u64,
    pub sel: Option<SelLabels>,
    /// The selection lookup in flight: (path, modified, gen).
    sel_asked: Option<(PathBuf, Option<SystemTime>, u64)>,
    pub picker: Option<Picker>,
    /// A picker is being built on the worker (hashing the chosen files).
    picker_pending: bool,
    /// Done work the App acts on (open a tab of files, show a toast).
    pub events: Vec<LabelEvent>,
}

#[derive(Clone, Debug)]
pub enum LabelQuery {
    Tag(i64, String),
    Person(i64, String),
    Favorites,
}

pub enum LabelEvent {
    /// The store changed (here or in scrub).
    Changed,
    Files { title: String, paths: Vec<PathBuf> },
    Error(String),
}

enum Job {
    Sel { path: PathBuf, modified: Option<SystemTime>, is_dir: bool, gen: u64 },
    Picker { paths: Vec<PathBuf>, pos: egui::Pos2 },
    Files { q: LabelQuery, title: String },
    /// Tag/untag picker items (hash known) or loose paths (hashed here).
    Tag { items: Vec<(PathBuf, Option<String>)>, tag: i64, on: bool },
    TagPaths { paths: Vec<PathBuf>, tag: i64, on: bool },
    Fav { hashes: Vec<String>, on: bool },
    NewTag { name: String, items: Vec<(PathBuf, Option<String>)> },
}

enum Reply {
    Opened(Result<bool, String>),
    Lists { tags: Vec<(Tag, usize)>, people: Vec<(i64, String, usize)>, favs: usize },
    Sel(SelLabels),
    Picker(Result<Picker, String>),
    Files { title: String, paths: Vec<PathBuf> },
    NewTag(i64),
    Error(String),
}

fn changed_stamp() -> Option<SystemTime> {
    std::fs::metadata(labels::changed_path()).and_then(|m| m.modified()).ok()
}

/// What a file (by content) or folder (by path) carries.
fn lookup(db: &Labels, path: &Path, is_dir: bool) -> (Vec<Tag>, Vec<String>, bool) {
    if is_dir {
        return (db.path_tags_of(path).unwrap_or_default(), Vec::new(), false);
    }
    // Labels go by what's in a file. Selecting a link to another computer
    // doesn't go there to read it, so it shows none.
    if crate::links::is_one_away(path) {
        return (Vec::new(), Vec::new(), false);
    }
    match db.hash_for(path) {
        Ok(h) => (db.tags_of(&h).unwrap_or_default(), db.people_in(&h).unwrap_or_default(), db.is_favorite(&h).unwrap_or(false)),
        Err(_) => (Vec::new(), Vec::new(), false),
    }
}

/// The files and folders on disk now for a tag, a person or the favourites
/// (id -1: a name the store doesn't know, which has none).
fn files_for(db: &Labels, q: &LabelQuery) -> Vec<PathBuf> {
    match q {
        LabelQuery::Tag(-1, _) | LabelQuery::Person(-1, _) => Vec::new(),
        LabelQuery::Tag(id, _) => db.files_with_tag(*id),
        LabelQuery::Person(id, _) => db.files_with_person(*id),
        LabelQuery::Favorites => db.favorite_files(),
    }
}

/// The sets for a typed `tag:` / `person:` / `fav` search: (wanted, left out).
/// Reads the store and checks every file is still there, so it runs on the
/// search's thread. Its own read-only connection: WAL reads never wait for
/// scrub's writer, and the timeout covers a checkpoint.
pub(super) fn label_sets(store: &Path, want: &[LabelQuery], unwanted: &[LabelQuery], cancel: &AtomicBool) -> (Vec<LabelSet>, Vec<LabelSet>) {
    let db = Labels::open_read_only(store).ok().flatten();
    if let Some(db) = &db {
        let _ = db.set_busy_timeout(2000);
    }
    let sets = |list: &[LabelQuery]| -> Vec<LabelSet> {
        list.iter()
            .map(|q| match &db {
                Some(db) if !cancel.load(Ordering::Relaxed) => Arc::new(files_for(db, q).into_iter().collect()),
                _ => LabelSet::default(),
            })
            .collect()
    };
    (sets(want), sets(unwanted))
}

/// Tagging goes by content, and an online-only file's content isn't here:
/// say so, and what to do about it. `total` is how many were chosen.
fn online_only_message(cloud: &[PathBuf], total: usize) -> String {
    match cloud {
        [one] => {
            let name = one.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| one.display().to_string());
            let rest = if total > 1 { ", or leave it out of the selection" } else { "" };
            format!("Can't tag \"{}\" yet: it's online only (in the cloud, not on this PC). Open it once to download it, then tag it{rest}.", truncate(&name, 40))
        }
        many => {
            let what = if many.len() == total { format!("these {total} files") } else { format!("{} of these {total} items", many.len()) };
            let rest = if many.len() == total { "" } else { ", or leave them out of the selection" };
            format!("Can't tag {what} yet: they're online only (in the cloud, not on this PC). Open them once to download them, then tag them{rest}.")
        }
    }
}

fn build_picker(db: &Labels, paths: &[PathBuf], pos: egui::Pos2) -> Result<Picker, String> {
    if db.read_only() {
        return Err("A newer scrub changed the labels store's format; update trees to edit tags.".into());
    }
    let mut items = Vec::new();
    let mut have: HashMap<i64, usize> = HashMap::new();
    let mut favs = 0;
    let mut cloud: Vec<PathBuf> = Vec::new();
    for p in paths {
        let (h, tags) = if p.is_dir() {
            (None, db.path_tags_of(p).unwrap_or_default())
        } else {
            let h = match db.hash_for(p) {
                Ok(h) => h,
                Err(e) if e.is::<labels::OnlineOnly>() => {
                    cloud.push(p.clone());
                    continue;
                }
                Err(e) => return Err(format!("Couldn't read {}: {e:#}", p.display())),
            };
            if db.is_favorite(&h).unwrap_or(false) {
                favs += 1;
            }
            let t = db.tags_of(&h).unwrap_or_default();
            (Some(h), t)
        };
        for t in tags {
            *have.entry(t.id).or_default() += 1;
        }
        items.push((p.clone(), h));
    }
    if !cloud.is_empty() {
        return Err(online_only_message(&cloud, paths.len()));
    }
    Ok(Picker { pos, items, have, favs, new_name: String::new(), focus_new: true })
}

fn tag_items(db: &Labels, items: &[(PathBuf, Option<String>)], tag: i64, on: bool) -> Result<(), String> {
    for (p, h) in items {
        let r = match h {
            Some(h) => db.set_tag(h, tag, on),
            None => db.set_path_tag(p, tag, on),
        };
        r.map_err(|e| format!("{e:#}"))?;
    }
    Ok(())
}

/// Tag or untag loose paths. Online-only files are passed over (and named in
/// the error) without keeping the others from being tagged.
fn tag_paths(db: &Labels, paths: &[PathBuf], tag: i64, on: bool) -> Result<(), String> {
    let mut cloud: Vec<PathBuf> = Vec::new();
    for p in paths {
        let r = if p.is_dir() { db.set_path_tag(p, tag, on) } else { db.hash_for(p).and_then(|h| db.set_tag(&h, tag, on)) };
        match r {
            Ok(()) => {}
            Err(e) if e.is::<labels::OnlineOnly>() => cloud.push(p.clone()),
            Err(e) => return Err(format!("{e:#}")),
        }
    }
    if cloud.is_empty() {
        return Ok(());
    }
    let mut msg = online_only_message(&cloud, cloud.len());
    if cloud.len() < paths.len() {
        msg.push_str(if on { " The rest are tagged." } else { " The rest are untagged." });
    }
    Err(msg)
}

/// Keep only the newest selection lookup: older ones are for files the user
/// already moved past, and each can cost a hash read.
fn coalesce(jobs: Vec<Job>) -> Vec<Job> {
    let last_sel = jobs.iter().rposition(|j| matches!(j, Job::Sel { .. }));
    jobs.into_iter().enumerate().filter(|(i, j)| !matches!(j, Job::Sel { .. }) || Some(*i) == last_sel).map(|(_, j)| j).collect()
}

/// How long until a store that wouldn't open is tried again.
const OPEN_AGAIN: Duration = Duration::from_secs(5);

fn lists(db: &Labels) -> anyhow::Result<Reply> {
    Ok(Reply::Lists { tags: db.tag_counts()?, people: db.people_counts()?, favs: db.favorite_count()? })
}

/// The labels worker: owns the db connection, answers jobs, re-reads the lists
/// when the store changes. Exits when the UI side is dropped.
fn worker(open: impl Fn() -> anyhow::Result<Labels>, again: Duration, stamp: impl Fn() -> Option<SystemTime>, jobs: Receiver<Job>, out: Sender<Reply>, wake: impl Fn()) {
    let send = |r: Reply| {
        let ok = out.send(r).is_ok();
        wake();
        ok
    };
    // It may only be locked for now: tried until it opens, each reason told once.
    let mut told = None;
    let db = loop {
        let why = match open() {
            Ok(db) => break db,
            Err(e) => format!("{e:#}"),
        };
        if told.as_ref() != Some(&why) {
            send(Reply::Opened(Err(why.clone())));
            told = Some(why);
        }
        let until = Instant::now() + again;
        loop {
            // Nothing to look up yet; taken so they don't pile up.
            match jobs.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    };
    send(Reply::Opened(Ok(db.read_only())));
    let mut last = stamp();
    // Lists that couldn't be read aren't empty ones: what's shown stays, and
    // they're read again.
    let mut unread = match lists(&db) {
        Ok(l) => {
            if !send(l) {
                return;
            }
            false
        }
        Err(_) => true,
    };
    loop {
        let first = match jobs.recv_timeout(Duration::from_secs(2)) {
            Ok(j) => Some(j),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let mut batch: Vec<Job> = first.into_iter().collect();
        batch.extend(jobs.try_iter());
        let mut changed = false;
        for job in coalesce(batch) {
            let r = match job {
                Job::Sel { path, modified, is_dir, gen } => {
                    let (tags, people, favorite) = lookup(&db, &path, is_dir);
                    Reply::Sel(SelLabels { path, modified, gen, tags, people, favorite })
                }
                Job::Picker { paths, pos } => Reply::Picker(build_picker(&db, &paths, pos)),
                Job::Files { q, title } => {
                    let paths = files_for(&db, &q);
                    Reply::Files { title, paths }
                }
                Job::Tag { items, tag, on } => {
                    changed = true;
                    match tag_items(&db, &items, tag, on) {
                        Ok(()) => continue,
                        Err(e) => Reply::Error(e),
                    }
                }
                Job::TagPaths { paths, tag, on } => {
                    changed = true;
                    match tag_paths(&db, &paths, tag, on) {
                        Ok(()) => continue,
                        Err(e) => Reply::Error(e),
                    }
                }
                Job::Fav { hashes, on } => {
                    changed = true;
                    match hashes.iter().try_for_each(|h| db.set_favorite(h, on)) {
                        Ok(()) => continue,
                        Err(e) => Reply::Error(format!("{e:#}")),
                    }
                }
                Job::NewTag { name, items } => {
                    changed = true;
                    match db.ensure_tag(&name).map_err(|e| format!("{e:#}")).and_then(|id| tag_items(&db, &items, id, true).map(|_| id)) {
                        Ok(id) => Reply::NewTag(id),
                        Err(e) => Reply::Error(e),
                    }
                }
            };
            if !send(r) {
                return;
            }
        }
        let now = stamp();
        if changed || unread || now != last {
            last = now;
            unread = match lists(&db) {
                Ok(l) => {
                    if !send(l) {
                        return;
                    }
                    false
                }
                Err(_) => true,
            };
        }
    }
}

impl LabelsUi {
    /// Start the worker on first use and take in what it finished. No IO here.
    pub fn poll(&mut self, ctx: &egui::Context) {
        if !self.started {
            self.started = true;
            let (jtx, jrx) = std::sync::mpsc::channel();
            let (rtx, rrx) = std::sync::mpsc::channel();
            let c = ctx.clone();
            let spawned = std::thread::Builder::new().name("labels".into()).spawn(move || worker(Labels::open, OPEN_AGAIN, changed_stamp, jrx, rtx, move || c.request_repaint()));
            if let Err(e) = spawned {
                self.error = Some(format!("Couldn't start the labels worker: {e}"));
                return;
            }
            self.jobs = Some(jtx);
            self.replies = Some(rrx);
        }
        let Some(rx) = &self.replies else { return };
        let replies: Vec<Reply> = rx.try_iter().collect();
        for r in replies {
            self.take(r);
        }
    }

    fn take(&mut self, r: Reply) {
        match r {
            Reply::Opened(Ok(ro)) => {
                self.open = Some(ro);
                self.error = None;
            }
            Reply::Opened(Err(e)) => self.error = Some(e),
            Reply::Lists { tags, people, favs } => {
                self.tags = tags;
                self.people = people;
                self.favs = favs;
                // Not for the first read: nothing changed yet.
                if self.gen > 0 {
                    self.events.push(LabelEvent::Changed);
                }
                self.gen += 1;
            }
            Reply::Sel(s) => {
                if self.sel_asked.as_ref().is_some_and(|(p, m, g)| *p == s.path && *m == s.modified && *g == s.gen) {
                    self.sel_asked = None;
                }
                self.sel = Some(s);
            }
            Reply::Picker(r) => {
                self.picker_pending = false;
                match r {
                    Ok(p) => self.picker = Some(p),
                    Err(e) => self.events.push(LabelEvent::Error(e)),
                }
            }
            Reply::Files { title, paths } => self.events.push(LabelEvent::Files { title, paths }),
            Reply::NewTag(id) => {
                if let Some(pk) = &mut self.picker {
                    pk.have.insert(id, pk.items.len());
                }
            }
            Reply::Error(e) => self.events.push(LabelEvent::Error(e)),
        }
    }

    fn send(&self, j: Job) -> bool {
        self.jobs.as_ref().is_some_and(|tx| tx.send(j).is_ok())
    }

    /// The store is open for writing.
    pub fn writable(&self) -> bool {
        self.open == Some(false)
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    fn not_open(&self) -> String {
        self.error.clone().unwrap_or_else(|| "The shared labels store isn't open yet.".into())
    }

    /// Tags and people for `e`, looked up on the worker once per selection (and
    /// again when the store changes). Until the answer lands this shows the last
    /// answer for the same file, else nothing.
    pub fn for_entry(&mut self, e: &Entry) -> Option<&SelLabels> {
        self.open?;
        let same = |s: &SelLabels| s.path == e.path && s.modified == e.modified;
        let fresh = self.sel.as_ref().is_some_and(|s| same(s) && s.gen == self.gen);
        let asked = self.sel_asked.as_ref().is_some_and(|(p, m, g)| *p == e.path && *m == e.modified && *g == self.gen);
        if !fresh && !asked && self.send(Job::Sel { path: e.path.clone(), modified: e.modified, is_dir: e.is_dir, gen: self.gen }) {
            self.sel_asked = Some((e.path.clone(), e.modified, self.gen));
        }
        self.sel.as_ref().filter(|s| same(s))
    }

    /// Open a tab of the files for a sidebar entry, as they are on disk now (when the worker answers).
    pub fn show_files(&mut self, q: LabelQuery, title: String) -> Result<(), String> {
        if !self.is_open() || !self.send(Job::Files { q, title }) {
            return Err(self.not_open());
        }
        Ok(())
    }

    /// Open the picker for these paths at `pos` once the worker hashed each file.
    pub fn open_picker(&mut self, paths: &[PathBuf], pos: egui::Pos2) -> Result<(), String> {
        if !self.is_open() {
            return Err(self.not_open());
        }
        if self.open == Some(true) {
            return Err("A newer scrub changed the labels store's format; update trees to edit tags.".into());
        }
        if self.picker_pending {
            return Ok(());
        }
        if !self.send(Job::Picker { paths: paths.to_vec(), pos }) {
            return Err(self.not_open());
        }
        self.picker_pending = true;
        Ok(())
    }

    fn apply_tag(&mut self, tag_id: i64, on: bool) {
        let Some(pk) = &mut self.picker else { return };
        pk.have.insert(tag_id, if on { pk.items.len() } else { 0 });
        let items = pk.items.clone();
        self.send(Job::Tag { items, tag: tag_id, on });
    }

    fn apply_fav(&mut self, on: bool) {
        let Some(pk) = &mut self.picker else { return };
        let hashes: Vec<String> = pk.items.iter().filter_map(|(_, h)| h.clone()).collect();
        pk.favs = if on { hashes.len() } else { 0 };
        self.send(Job::Fav { hashes, on });
    }

    fn new_tag(&mut self, name: &str) {
        let Some(pk) = &self.picker else { return };
        let items = pk.items.clone();
        self.send(Job::NewTag { name: name.to_string(), items });
    }

    /// Tag or untag files (by content) and folders (by path), outside the picker.
    pub fn set_tag_on(&mut self, paths: &[PathBuf], tag_id: i64, on: bool) -> Result<(), String> {
        if !self.writable() || !self.send(Job::TagPaths { paths: paths.to_vec(), tag: tag_id, on }) {
            return Err(self.not_open());
        }
        Ok(())
    }
}

/// A rounded label chip; returns the × button's response when `removable`.
pub fn chip(ui: &mut egui::Ui, th: &Theme, icon: Icon, text: &str, removable: bool) -> Option<egui::Response> {
    let mut x = None;
    egui::Frame::new().fill(th.hover).corner_radius(10).inner_margin(egui::Margin { left: 6, right: if removable { 2 } else { 8 }, top: 2, bottom: 2 }).show(ui, |ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
            icons::paint(ui.painter(), r, icon, th.text_weak);
            ui.label(RichText::new(text).color(th.text).size(13.0));
            if removable {
                x = Some(icons::button(ui, Icon::Close, 16.0, false, true, "Remove this tag"));
            }
        });
    });
    x
}

impl App {
    /// Tags, Favourites and People in the sidebar. Hidden while the store is empty.
    pub(crate) fn labels_section(&mut self, ui: &mut egui::Ui, th: &Theme) {
        let has_favs = self.labels.favs > 0;
        if self.labels.tags.is_empty() && self.labels.people.is_empty() && !has_favs {
            return;
        }
        let showing = self.tab_ref().search.as_ref().map(|s| s.query.clone());
        if !self.labels.tags.is_empty() || has_favs {
            ui.add_space(8.0);
            section(ui, th, "Tags");
            if has_favs {
                let title = "Favourites".to_string();
                if side_item(ui, th, Icon::Star, &title, showing.as_deref() == Some("Favourites"), None).on_hover_text("Files you or scrub marked as favourites").clicked() {
                    self.actions.push(Action::ShowLabel(LabelQuery::Favorites));
                }
            }
            for (t, n) in self.labels.tags.clone() {
                let title = format!("Tag: {}", t.name);
                let r = side_item(ui, th, Icon::Tag, &format!("{}  ({n})", t.name), showing.as_deref() == Some(title.as_str()), None);
                if r.clicked() {
                    self.actions.push(Action::ShowLabel(LabelQuery::Tag(t.id, t.name.clone())));
                }
                if let Some(p) = r.dnd_release_payload::<crate::browser::DragFiles>() {
                    self.actions.push(Action::TagFiles { paths: p.0.clone(), tag: t.id });
                }
                r.on_hover_text("Drop files here to tag them");
            }
        }
        if !self.labels.people.is_empty() {
            ui.add_space(8.0);
            section(ui, th, "People");
            for (id, name, n) in self.labels.people.clone() {
                let title = format!("Person: {name}");
                if side_item(ui, th, Icon::Person, &format!("{name}  ({n})"), showing.as_deref() == Some(title.as_str()), None).on_hover_text("Named in scrub").clicked() {
                    self.actions.push(Action::ShowLabel(LabelQuery::Person(id, name.clone())));
                }
            }
        }
    }

    /// Chips under the file name in the preview pane, with "+ Tag" to open the picker.
    pub(crate) fn label_chips(&mut self, ui: &mut egui::Ui, th: &Theme, e: &Entry) {
        let Some(sel) = self.labels.for_entry(e) else { return };
        let (tags, people, fav) = (sel.tags.clone(), sel.people.clone(), sel.favorite);
        let ro = !self.labels.writable();
        let mut remove = None;
        let mut add_at = None;
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
            if fav {
                chip(ui, th, Icon::Star, "Favourite", false);
            }
            for t in &tags {
                if let Some(x) = chip(ui, th, Icon::Tag, &t.name, !ro) {
                    if x.clicked() {
                        remove = Some(t.id);
                    }
                }
            }
            for p in &people {
                chip(ui, th, Icon::Person, p, false);
            }
            if !ro {
                let r = ui.add(egui::Button::new(RichText::new("+ Tag").size(13.0)).small()).on_hover_text("Tag this (shared with scrub)");
                if r.clicked() {
                    add_at = Some(r.rect.left_bottom());
                }
            }
        });
        if let Some(id) = remove {
            self.actions.push(Action::Untag { paths: vec![e.path.clone()], tag: id });
        }
        if let Some(pos) = add_at {
            self.actions.push(Action::TagPicker { paths: vec![e.path.clone()], pos: Some(pos) });
        }
    }

    /// The picker popup: tick tags on or off for every chosen item, or type a new one.
    pub(crate) fn tag_picker(&mut self, ctx: &egui::Context) {
        let Some(pk) = &self.labels.picker else { return };
        let th = self.theme;
        let n = pk.items.len();
        let any_files = pk.items.iter().any(|(_, h)| h.is_some());
        let pos = pk.pos;
        let tags = self.labels.tags.clone();
        let mut toggle: Option<(i64, bool)> = None;
        let mut fav: Option<bool> = None;
        let mut create: Option<String> = None;
        let mut close = false;
        let screen = ctx.screen_rect();
        let w = 260.0;
        let pos = egui::pos2(pos.x.min(screen.right() - w - 30.0), pos.y.min(screen.bottom() - 120.0).max(screen.top()));
        let area = egui::Area::new(egui::Id::new("tag-picker")).order(egui::Order::Foreground).fixed_pos(pos).show(ctx, |ui| {
            egui::Frame::popup(&ctx.style()).fill(th.card).corner_radius(10).inner_margin(12).show(ui, |ui| {
                ui.set_width(w);
                let pk = self.labels.picker.as_mut().unwrap();
                let what = if n == 1 { pk.items[0].0.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default() } else { format!("{n} items") };
                ui.label(RichText::new(format!("Tags for {}", truncate(&what, 34))).strong().color(th.text));
                ui.label(RichText::new("Shared with scrub").color(th.text_faint).size(12.0));
                ui.add_space(6.0);
                let r = ui.add(egui::TextEdit::singleline(&mut pk.new_name).hint_text("New tag, then Enter").desired_width(f32::INFINITY));
                if pk.focus_new {
                    r.request_focus();
                    pk.focus_new = false;
                }
                let typed = pk.new_name.trim().to_string();
                if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !typed.is_empty() {
                    create = Some(typed.clone());
                }
                ui.add_space(4.0);
                // Matching tags first while typing.
                let q = typed.to_lowercase();
                egui::ScrollArea::vertical().max_height(280.0).show(ui, |ui| {
                    if any_files {
                        let all = pk.favs == pk.items.iter().filter(|(_, h)| h.is_some()).count() && pk.favs > 0;
                        let mut on = all;
                        let label = if pk.favs > 0 && !all { "Favourite (some)" } else { "Favourite" };
                        if ui.checkbox(&mut on, label).changed() {
                            fav = Some(on);
                        }
                        ui.separator();
                    }
                    for (t, _) in tags.iter().filter(|(t, _)| q.is_empty() || t.name.to_lowercase().contains(&q)) {
                        let have = pk.have.get(&t.id).copied().unwrap_or(0);
                        let mut on = have == n;
                        let label = if have > 0 && have < n { format!("{} (some)", t.name) } else { t.name.clone() };
                        if ui.checkbox(&mut on, label).changed() {
                            toggle = Some((t.id, on));
                        }
                    }
                    if tags.is_empty() {
                        ui.label(RichText::new("No tags yet. Type one above.").color(th.text_faint).size(13.0));
                    }
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if !typed.is_empty() && !tags.iter().any(|(t, _)| t.name.eq_ignore_ascii_case(&typed)) && ui.button(format!("Add \"{}\"", truncate(&typed, 18))).clicked() {
                        create = Some(typed.clone());
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Done").clicked() {
                            close = true;
                        }
                    });
                });
            });
        });
        if let Some((id, on)) = toggle {
            self.labels.apply_tag(id, on);
        }
        if let Some(on) = fav {
            self.labels.apply_fav(on);
        }
        if let Some(name) = create {
            self.labels.new_tag(&name);
            if let Some(pk) = &mut self.labels.picker {
                pk.new_name.clear();
                pk.focus_new = true;
            }
        }
        let clicked_outside = ctx.input(|i| i.pointer.any_pressed()) && ctx.pointer_latest_pos().is_some_and(|p| !area.response.rect.contains(p));
        if close || clicked_outside || ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.labels.picker = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("trees-tagsui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn next(rx: &Receiver<Reply>) -> Reply {
        rx.recv_timeout(Duration::from_secs(10)).expect("worker reply")
    }

    #[test]
    fn only_the_newest_selection_is_looked_up() {
        let sel = |n: &str| Job::Sel { path: PathBuf::from(n), modified: None, is_dir: false, gen: 0 };
        let jobs = coalesce(vec![sel("a"), Job::Fav { hashes: vec![], on: true }, sel("b"), sel("c")]);
        assert_eq!(jobs.len(), 2);
        assert!(matches!(&jobs[1], Job::Sel { path, .. } if path == Path::new("c")));
    }

    #[test]
    fn label_sets_come_from_the_store() {
        let d = tmp("sets");
        let store = d.join("labels.db");
        let go = AtomicBool::new(false);
        // No store yet: every set is empty, and none is created.
        let (want, not) = label_sets(&store, &[LabelQuery::Favorites], &[LabelQuery::Tag(1, String::new())], &go);
        assert!(want.len() == 1 && not.len() == 1 && want[0].is_empty() && not[0].is_empty());
        assert!(!store.exists());
        let (a, b) = (d.join("a.txt"), d.join("b.txt"));
        std::fs::write(&a, "aa").unwrap();
        std::fs::write(&b, "bb").unwrap();
        let db = Labels::open_at(&store).unwrap();
        let tag = db.ensure_tag("trip").unwrap();
        db.set_tag(&db.hash_for(&a).unwrap(), tag, true).unwrap();
        db.set_favorite(&db.hash_for(&b).unwrap(), true).unwrap();
        let real = |p: &Path| labels::real_path(p).unwrap();
        let q = [LabelQuery::Tag(tag, "trip".into()), LabelQuery::Tag(-1, String::new())];
        let (want, not) = label_sets(&store, &q, &[LabelQuery::Favorites], &go);
        assert!(want[0].len() == 1 && want[0].contains(&real(&a)));
        assert!(want[1].is_empty(), "an unknown name has no files");
        assert!(not[0].len() == 1 && not[0].contains(&real(&b)));
        go.store(true, Ordering::Relaxed);
        assert!(label_sets(&store, &q, &[], &go).0.iter().all(|s| s.is_empty()), "cancelled: not looked up");
        drop(db);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    #[test]
    fn a_link_to_another_computer_isnt_read_for_its_labels() {
        let d = tmp("away");
        let (real, link) = (d.join("a.txt"), d.join("link.txt"));
        std::fs::write(&real, b"words").unwrap();
        if !crate::links::tests::unsure(&link, &real) {
            return;
        }
        let db = Labels::open_at(&d.join("labels.db")).unwrap();
        db.set_favorite(&db.hash_for(&real).unwrap(), true).unwrap();
        assert!(lookup(&db, &real, false).2);
        assert!(!lookup(&db, &link, false).2);
        drop(db);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    #[test]
    fn tagging_an_online_only_file_says_what_to_do() {
        let d = tmp("cloud");
        let (here, cloud) = (d.join("here.txt"), d.join("cloud.txt"));
        std::fs::write(&here, "here").unwrap();
        std::fs::write(&cloud, "cloud").unwrap();
        crate::cloud::mark_for_test(&cloud, true);
        let db = Labels::open_at(&d.join("labels.db")).unwrap();
        let tag = db.ensure_tag("trip").unwrap();
        let pos = egui::Pos2::ZERO;
        let e = build_picker(&db, &[cloud.clone()], pos).err().unwrap();
        assert!(e.contains("\"cloud.txt\"") && e.contains("online only") && e.contains("Open it once to download it"), "{e}");
        assert!(!e.contains(&d.display().to_string()), "the name, not the whole path: {e}");
        let e = build_picker(&db, &[here.clone(), cloud.clone()], pos).err().unwrap();
        assert!(e.contains("leave it out"), "{e}");
        // Dropped on a tag: the others are still tagged.
        let e = tag_paths(&db, &[cloud.clone(), here.clone()], tag, true).unwrap_err();
        assert!(e.contains("cloud.txt") && e.ends_with("The rest are tagged."), "{e}");
        assert_eq!(db.tags_of(&db.hash_for(&here).unwrap()).unwrap().len(), 1);
        // Downloaded: works.
        crate::cloud::mark_for_test(&cloud, false);
        tag_paths(&db, &[cloud.clone()], tag, true).unwrap();
        assert!(build_picker(&db, &[here, cloud], pos).is_ok());
        assert!(online_only_message(&[PathBuf::from("a"), PathBuf::from("b")], 5).starts_with("Can't tag 2 of these 5 items yet"));
        drop(db);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Locked as a whole, that is: a program that's only writing to it is no
    /// hindrance (see `someone_writing_doesnt_keep_the_store_shut`).
    #[test]
    fn a_store_that_wont_open_is_tried_again() {
        assert_eq!(OPEN_AGAIN, Duration::from_secs(5));
        let d = tmp("again");
        let db = d.join("labels.db");
        let (jtx, jrx) = std::sync::mpsc::channel();
        let (rtx, rrx) = std::sync::mpsc::channel();
        let tries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = tries.clone();
        let open = move || {
            anyhow::ensure!(n.fetch_add(1, Ordering::SeqCst) >= 3, "database is locked");
            Labels::open_at(&db)
        };
        std::thread::spawn(move || worker(open, Duration::from_millis(20), || None, jrx, rtx, || {}));
        let mut ui = LabelsUi { started: true, ..Default::default() };
        ui.take(next(&rrx));
        assert!(!ui.is_open() && ui.not_open().contains("locked"));
        // Told once, not at every try.
        ui.take(next(&rrx));
        assert!(ui.is_open() && ui.error.is_none());
        assert_eq!(tries.load(Ordering::SeqCst), 4);
        assert!(matches!(next(&rrx), Reply::Lists { .. }));
        drop(jtx);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn someone_writing_doesnt_keep_the_store_shut() {
        let d = tmp("writing");
        let path = d.join("labels.db");
        Labels::open_at(&path).unwrap().ensure_tag("trip").unwrap();
        let side = rusqlite::Connection::open(&path).unwrap();
        side.execute_batch("BEGIN IMMEDIATE; UPDATE tags SET color='x';").unwrap();
        let began = Instant::now();
        assert_eq!(Labels::open_at(&path).unwrap().tag_counts().unwrap().len(), 1);
        assert!(began.elapsed() < Duration::from_secs(4), "it waited for the writer");
        drop(side);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn lists_that_cant_be_read_arent_empty_ones() {
        let d = tmp("unread");
        let path = d.join("labels.db");
        Labels::open_at(&path).unwrap().ensure_tag("trip").unwrap();
        let side = rusqlite::Connection::open(&path).unwrap();
        side.execute_batch("ALTER TABLE tags RENAME TO away").unwrap();
        let (jtx, jrx) = std::sync::mpsc::channel();
        let (rtx, rrx) = std::sync::mpsc::channel();
        std::thread::spawn(move || worker(move || Labels::open_at(&path), OPEN_AGAIN, || None, jrx, rtx, || {}));
        assert!(matches!(next(&rrx), Reply::Opened(Ok(_))));
        assert!(rrx.recv_timeout(Duration::from_millis(300)).is_err(), "nothing to say yet");
        side.execute_batch("ALTER TABLE away RENAME TO tags").unwrap();
        match next(&rrx) {
            Reply::Lists { tags, .. } => assert_eq!(tags.len(), 1),
            _ => panic!("expected the lists"),
        }
        drop((jtx, side));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn worker_answers_and_doesnt_reload_without_a_changes_file() {
        let d = tmp("worker");
        let db = d.join("labels.db");
        let file = d.join("clip.mp4");
        std::fs::write(&file, b"some video bytes").unwrap();
        let (jtx, jrx) = std::sync::mpsc::channel();
        let (rtx, rrx) = std::sync::mpsc::channel();
        let open_path = db.clone();
        // No labels.db.changed file: the stamp stays None.
        std::thread::spawn(move || worker(move || Labels::open_at(&open_path), OPEN_AGAIN, || None, jrx, rtx, || {}));
        assert!(matches!(next(&rrx), Reply::Opened(Ok(false))));
        assert!(matches!(next(&rrx), Reply::Lists { .. }));
        // Tag the file through the worker, then look it up.
        jtx.send(Job::NewTag { name: "trip".into(), items: vec![(file.clone(), Some(labels::hash_file(&file).unwrap()))] }).unwrap();
        assert!(matches!(next(&rrx), Reply::NewTag(_)));
        match next(&rrx) {
            Reply::Lists { tags, .. } => assert_eq!(tags.len(), 1),
            _ => panic!("expected lists after a write"),
        }
        jtx.send(Job::Sel { path: file.clone(), modified: None, is_dir: false, gen: 1 }).unwrap();
        match next(&rrx) {
            Reply::Sel(s) => assert_eq!(s.tags.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["trip"]),
            _ => panic!("expected the selection"),
        }
        // The old loop re-read everything every 2 s when there was no
        // changes file; now nothing more arrives.
        assert!(rrx.recv_timeout(Duration::from_millis(2600)).is_err());
        drop(jtx);
        let _ = std::fs::remove_dir_all(&d);
    }
}
