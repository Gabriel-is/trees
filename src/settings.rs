//! What trees remembers between runs, as JSON in the config folder
//! (%APPDATA%\trees on Windows, ~/.config/trees on Linux).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::entries::Sort;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ViewMode {
    #[default]
    Grid,
    Details,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub dark: bool,
    /// Theme name (Theme::all); empty = Dark or Light from `dark`.
    pub theme: String,
    pub view: ViewMode,
    /// Tile width in the grid (Ctrl+wheel changes it).
    pub tile: f32,
    pub sort: Sort,
    pub show_hidden: bool,
    pub show_extensions: bool,
    pub preview_pane: bool,
    pub pane_width: f32,
    pub sidebar_width: f32,
    /// Hover previews play with sound from the start.
    pub hover_sound: bool,
    /// Hover previews at all (off = still thumbnails only).
    pub hover_play: bool,
    pub pinned: Vec<PathBuf>,
    /// Named sets of folders that open together as tabs ("Work", "Videos").
    pub groups: Vec<Group>,
    /// Several folders and labelled files in one view each (shelf.rs).
    pub shelves: Vec<crate::shelf::Shelf>,
    /// Download updates in the background and install them when trees closes.
    pub auto_update: bool,
    /// Offer pre-releases too (all trees releases are pre-releases for now).
    pub update_prerelease: bool,
    pub recent: Vec<PathBuf>,
    /// Folders open in tabs when trees closed.
    pub tabs: Vec<PathBuf>,
    /// Old fixed widths (date, type, size); read once into `details_columns`.
    pub details_cols: [f32; 3],
    /// Details view columns in order, with widths (header right-click adds
    /// and removes, drag moves, edges resize). Empty = not set yet: made
    /// from `details_cols` and `details_extra` on load.
    pub details_columns: Vec<crate::columns::ColSpec>,
    /// The hover peek over folders (summary and first items). Off by default.
    pub folder_peek: bool,
    /// Folder faces: which faces each kind of folder shows, and path rules.
    pub face_decks: crate::faces::Decks,
    /// Extra details columns about folders (header right-click toggles them).
    pub details_extra: Vec<ExtraCol>,
    /// Details view sorted by one of the extra columns (and descending?);
    /// None = the regular sort.
    pub extra_sort: Option<(ExtraCol, bool)>,
    /// The live folder insights in the right pane when nothing is selected.
    pub insights: bool,
    /// Insights type ring by size (else by count).
    pub insights_by_size: bool,
    /// Tree map direction.
    pub treemap_orient: Orient,
    /// Tree map line style.
    pub treemap_lines: Lines,
    /// The Easter egg theme being worn (eggs.rs id; empty = none), and the
    /// ones found so far (they show in View → Theme once found).
    pub egg: String,
    pub eggs_found: Vec<String>,
    /// Tools → Agent access (app/agent.rs; off until turned on).
    pub agent_on: bool,
    /// Tools → Share on home network (share/; off until turned on).
    pub share_on: bool,
    /// The home key: opens the sharing server to the person's own scripts,
    /// and a new one signs every phone out (made when sharing is first turned
    /// on). Other trees pair instead.
    pub share_key: String,
    /// This computer's name on the network; empty = the computer's name.
    pub share_name: String,
    /// The networks sharing was turned on in (share/netid.rs); on any other
    /// it's paused.
    pub share_networks: Vec<String>,
    /// `share_networks` is in use. False in settings from before it existed:
    /// sharing that's already on then adopts the network it's on, once.
    pub share_networks_set: bool,
    /// trees' own right-click menu: order, hidden items, pinned Windows verbs (ctxmenu.rs).
    pub menu: crate::ctxmenu::MenuPrefs,
    /// Folders of the pinned tabs (they open first, as pinned).
    pub pinned_tabs: Vec<PathBuf>,
    /// This run was started on one folder ("Open in trees", a shortcut):
    /// closing it keeps the tabs saved from a normal run instead of
    /// replacing them with that one folder. Not saved.
    #[serde(skip)]
    pub keep_saved_tabs: bool,
}

impl Settings {
    /// Make `details_columns` ready to draw: built from the old settings the
    /// first time, cleaned up after that.
    pub fn fix_columns(&mut self) {
        if self.details_columns.is_empty() {
            self.details_columns = crate::columns::migrate(self.details_cols, &self.details_extra);
        } else {
            crate::columns::normalize(&mut self.details_columns);
        }
    }

    /// Keep `details_extra` (what older builds read) in step with the columns.
    pub fn sync_extra_from_columns(&mut self) {
        let folder_size = self.details_extra.contains(&ExtraCol::FolderSize);
        self.details_extra = self.details_columns.iter().filter_map(|s| s.col.extra()).collect();
        if folder_size {
            self.details_extra.insert(0, ExtraCol::FolderSize);
        }
    }

    /// The tabs to remember when trees closes with `open` showing.
    pub fn tabs_on_exit(&self, open: Vec<PathBuf>) -> Vec<PathBuf> {
        if self.keep_saved_tabs {
            self.tabs.clone()
        } else {
            open
        }
    }
}

/// Which way the tree map grows: left to right, top down, or whichever
/// fits the window and the tree best.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Orient {
    #[default]
    Auto,
    Horizontal,
    Vertical,
}

/// How the tree map draws its lines: one smooth curve per child, or a
/// shared trunk with a tap into each child (corners rounded or sharp).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Lines {
    Curved,
    #[default]
    Rounded,
    Straight,
}

/// Optional columns in the details view, worked out lazily per folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExtraCol {
    /// Folders show their total size in the Size column.
    FolderSize,
    Items,
    Subfolders,
    /// Newest change anywhere inside.
    Newest,
    TypeMix,
}

impl ExtraCol {
    pub const ALL: [ExtraCol; 5] = [ExtraCol::FolderSize, ExtraCol::Items, ExtraCol::Subfolders, ExtraCol::Newest, ExtraCol::TypeMix];

    pub fn label(self) -> &'static str {
        match self {
            ExtraCol::FolderSize => "Folder sizes",
            ExtraCol::Items => "Items",
            ExtraCol::Subfolders => "Subfolders",
            ExtraCol::Newest => "Newest inside",
            ExtraCol::TypeMix => "Type mix",
        }
    }

    /// Column width; FolderSize has none (it fills the Size column).
    pub fn width(self) -> f32 {
        match self {
            ExtraCol::FolderSize => 0.0,
            ExtraCol::Items => 70.0,
            ExtraCol::Subfolders => 86.0,
            ExtraCol::Newest => 130.0,
            ExtraCol::TypeMix => 110.0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
pub struct Group {
    pub name: String,
    pub paths: Vec<PathBuf>,
}

/// Move item `from` to sit where item `to` is (drag to reorder).
pub fn move_item<T>(v: &mut Vec<T>, from: usize, to: usize) {
    if from < v.len() && to < v.len() && from != to {
        let x = v.remove(from);
        v.insert(to, x);
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            dark: true,
            theme: String::new(),
            view: ViewMode::Grid,
            tile: 168.0,
            sort: Sort::default(),
            show_hidden: false,
            show_extensions: true,
            preview_pane: true,
            pane_width: 340.0,
            sidebar_width: 210.0,
            hover_sound: false,
            hover_play: true,
            pinned: Vec::new(),
            groups: Vec::new(),
            shelves: Vec::new(),
            auto_update: true,
            update_prerelease: true,
            recent: Vec::new(),
            tabs: Vec::new(),
            details_cols: [170.0, 150.0, 90.0],
            details_columns: Vec::new(),
            folder_peek: false,
            face_decks: Default::default(),
            details_extra: vec![ExtraCol::FolderSize],
            extra_sort: None,
            insights: true,
            insights_by_size: true,
            treemap_orient: Orient::Auto,
            treemap_lines: Lines::Rounded,
            egg: String::new(),
            eggs_found: Vec::new(),
            agent_on: false,
            share_on: false,
            share_key: String::new(),
            share_name: String::new(),
            share_networks: Vec::new(),
            share_networks_set: false,
            menu: Default::default(),
            pinned_tabs: Vec::new(),
            keep_saved_tabs: false,
        }
    }
}

pub fn config_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("TREES_CONFIG_DIR") {
        return PathBuf::from(d);
    }
    // Worked out once: it's asked for all the time (it used to stat two
    // folders on every call).
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let base = dirs::config_dir().unwrap_or_else(std::env::temp_dir);
        let dir = base.join("trees");
        migrate_from_sift(&base.join("sift"), &dir);
        dir
    })
    .clone()
}

/// The config folder's sub-folders that are only caches (the app makes
/// them again), not worth copying when moving the config.
const CACHE_DIRS: &[&str] = &["scans", "thumbs", "cache"];

/// trees was called sift: the first run copies the old config folder
/// (settings, notes, links...) into the new one. The old folder stays.
/// The copy goes into `trees.migrating` first and is renamed only when all
/// of it made it, so a copy cut short (a locked file, a full disk) is tried
/// again next time instead of leaving a half folder that looks like a fresh
/// install (review D5). Caches aren't copied. True when it moved the config.
fn migrate_from_sift(old: &Path, new: &Path) -> bool {
    if new.exists() || !old.is_dir() {
        return false;
    }
    fn copy(from: &Path, to: &Path, top: bool) -> std::io::Result<()> {
        std::fs::create_dir_all(to)?;
        for e in std::fs::read_dir(from)? {
            let e = e?;
            let t = to.join(e.file_name());
            let ft = e.file_type()?;
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if top && CACHE_DIRS.iter().any(|c| e.file_name().to_string_lossy().eq_ignore_ascii_case(c)) {
                    continue;
                }
                copy(&e.path(), &t, false)?;
            } else {
                std::fs::copy(e.path(), t)?;
            }
        }
        Ok(())
    }
    let Some(name) = new.file_name() else { return false };
    let staging = new.with_file_name(format!("{}.migrating", name.to_string_lossy()));
    // Only ever our own unfinished copy from a try that was cut short.
    if staging.exists() && std::fs::remove_dir_all(&staging).is_err() {
        return false;
    }
    if copy(old, &staging, true).is_err() {
        let _ = std::fs::remove_dir_all(&staging);
        return false;
    }
    std::fs::rename(&staging, new).is_ok()
}

/// Set when settings.json is there but couldn't be read at all (locked,
/// no permission): saving then would replace it with defaults, so don't.
static SAVE_BLOCKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What went wrong reading settings.json, for a message ("kept a copy at …").
pub static LOAD_PROBLEM: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Keep a copy of a settings file that couldn't be read in full, next to
/// it, as `settings.json.bad-<date>`. Never overwrites an older copy.
fn back_up(path: &Path, bytes: &[u8]) -> Option<PathBuf> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let name = path.file_name()?.to_string_lossy().into_owned();
    let mut n = 1;
    loop {
        let b = path.with_file_name(if n == 1 { format!("{name}.bad-{stamp}") } else { format!("{name}.bad-{stamp}-{n}") });
        // create_new: an existing backup is never touched.
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&b) {
            Ok(mut f) => {
                use std::io::Write;
                return f.write_all(bytes).ok().map(|_| b);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => n += 1,
            Err(_) => return None,
        }
    }
}

fn parses(doc: &serde_json::Value) -> bool {
    serde_json::from_value::<Settings>(doc.clone()).is_ok()
}

/// Put `value` at `doc[key]` if the whole document still parses; when it
/// doesn't, go one level down (object keys, array items) and keep every part
/// that does. What's dropped is listed in `bad` (falls back to the default).
fn salvage(doc: &mut serde_json::Value, at: &[String], key: &str, value: serde_json::Value, bad: &mut Vec<String>) {
    use serde_json::Value;
    fn slot<'a>(doc: &'a mut Value, at: &[String]) -> &'a mut serde_json::Map<String, Value> {
        let mut v = doc;
        for k in at {
            v = v.get_mut(k).expect("salvage path exists");
        }
        v.as_object_mut().expect("salvage path is an object")
    }
    let name = if at.is_empty() { key.to_string() } else { format!("{}.{key}", at.join(".")) };
    let before = slot(doc, at).insert(key.to_string(), value.clone());
    if parses(doc) {
        return;
    }
    let restore = |doc: &mut Value| match &before {
        Some(b) => {
            slot(doc, at).insert(key.to_string(), b.clone());
        }
        None => {
            slot(doc, at).remove(key);
        }
    };
    match value {
        Value::Object(m) => {
            slot(doc, at).insert(key.to_string(), Value::Object(Default::default()));
            if !parses(doc) {
                restore(doc);
                bad.push(name);
                return;
            }
            let mut inner = at.to_vec();
            inner.push(key.to_string());
            for (k, v) in m {
                salvage(doc, &inner, &k, v, bad);
            }
        }
        Value::Array(items) => {
            slot(doc, at).insert(key.to_string(), Value::Array(Vec::new()));
            if !parses(doc) {
                restore(doc);
                bad.push(name);
                return;
            }
            let mut dropped = 0;
            for it in items {
                let arr = slot(doc, at).get_mut(key).and_then(Value::as_array_mut).expect("array");
                arr.push(it);
                if !parses(doc) {
                    slot(doc, at).get_mut(key).and_then(Value::as_array_mut).expect("array").pop();
                    dropped += 1;
                }
            }
            if dropped > 0 {
                bad.push(format!("{dropped} item{} of {name}", if dropped == 1 { "" } else { "s" }));
            }
        }
        _ => {
            restore(doc);
            bad.push(name);
        }
    }
}

/// Read settings leniently: a value this build can't read (a typo, or a
/// newer trees' new option) falls back to its default on its own, and the
/// rest is kept. Returns the settings and, when anything was lost, a note.
/// The original file is copied to `settings.json.bad-<date>` first, since
/// the next save writes the cleaned-up version.
pub fn load_from(path: &Path) -> (Settings, Option<String>) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Settings::default(), None),
        Err(e) => {
            SAVE_BLOCKED.store(true, std::sync::atomic::Ordering::Relaxed);
            return (Settings::default(), Some(format!("Couldn't read {} ({e}); settings won't be saved this time so it stays as it is.", path.display())));
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    if let Ok(s) = serde_json::from_str::<Settings>(&text) {
        return (s, None);
    }
    let kept = |what: &str| match back_up(path, &bytes) {
        Some(b) => format!("{what}; the old file is kept as {}", b.display()),
        None => {
            // No copy, so don't let a save replace the only one.
            SAVE_BLOCKED.store(true, std::sync::atomic::Ordering::Relaxed);
            format!("{what}; couldn't keep a copy, so settings won't be saved this time")
        }
    };
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(serde_json::Value::Object(m)) => {
            let mut doc = serde_json::Value::Object(Default::default());
            let mut bad = Vec::new();
            for (k, v) in m {
                salvage(&mut doc, &[], &k, v, &mut bad);
            }
            let s = serde_json::from_value(doc).unwrap_or_default();
            (s, Some(kept(&format!("Some settings couldn't be read and went back to their defaults ({})", bad.join(", ")))))
        }
        _ => (Settings::default(), Some(kept("settings.json couldn't be read, so trees started with default settings"))),
    }
}

impl Settings {
    pub fn load() -> Settings {
        let (mut s, problem) = load_from(&config_dir().join("settings.json"));
        s.fix_columns();
        if let Some(p) = problem {
            eprintln!("trees: {p}");
            *LOAD_PROBLEM.lock().unwrap() = Some(p);
        }
        s
    }

    pub fn save(&self) {
        if SAVE_BLOCKED.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let dir = config_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let tmp = dir.join("settings.json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(tmp, dir.join("settings.json"));
            }
        }
    }

    pub fn remember_recent(&mut self, p: &std::path::Path) {
        self.recent.retain(|r| r != p);
        self.recent.insert(0, p.to_path_buf());
        self.recent.truncate(12);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_sift_config_moves_over_whole_or_not_at_all() {
        let d = std::env::temp_dir().join(format!("trees-settings-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (old, new) = (d.join("sift"), d.join("trees"));
        std::fs::create_dir_all(old.join("scans")).unwrap();
        std::fs::create_dir_all(old.join("notes/2026")).unwrap();
        std::fs::write(old.join("settings.json"), "{\"share_name\": \"Desk\"}").unwrap();
        std::fs::write(old.join("notes/2026/a.txt"), "note").unwrap();
        std::fs::write(old.join("scans/c.bin"), vec![0u8; 1000]).unwrap();
        // A try that was cut short left a staging folder: it's redone.
        std::fs::create_dir_all(d.join("trees.migrating")).unwrap();
        std::fs::write(d.join("trees.migrating/settings.json"), "half").unwrap();
        // A file that can't be read stops the copy, and nothing shows up as `trees`.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(old.join("settings.json")).unwrap();
            assert!(!super::migrate_from_sift(&old, &new));
            assert!(!new.exists() && !d.join("trees.migrating").exists());
            drop(lock);
        }
        assert!(super::migrate_from_sift(&old, &new));
        assert_eq!(std::fs::read_to_string(new.join("settings.json")).unwrap(), "{\"share_name\": \"Desk\"}");
        assert_eq!(std::fs::read_to_string(new.join("notes/2026/a.txt")).unwrap(), "note");
        assert!(!new.join("scans").exists(), "caches aren't copied");
        assert!(!d.join("trees.migrating").exists());
        assert!(old.join("settings.json").exists() && old.join("scans/c.bin").exists(), "the old folder stays");
        // Done once: an existing trees folder is never touched again.
        std::fs::write(new.join("settings.json"), "mine now").unwrap();
        assert!(!super::migrate_from_sift(&old, &new));
        assert_eq!(std::fs::read_to_string(new.join("settings.json")).unwrap(), "mine now");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn move_item_reorders() {
        let mut v = vec!['a', 'b', 'c', 'd'];
        super::move_item(&mut v, 0, 2);
        assert_eq!(v, ['b', 'c', 'a', 'd']);
        super::move_item(&mut v, 3, 0);
        assert_eq!(v, ['d', 'b', 'c', 'a']);
        super::move_item(&mut v, 9, 0);
        assert_eq!(v.len(), 4);
    }

    #[test]
    fn groups_survive_a_save() {
        let mut s = super::Settings::default();
        s.groups.push(super::Group { name: "Work".into(), paths: vec!["/a".into(), "/b".into()] });
        let back: super::Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.groups, s.groups);
    }

    use super::*;

    #[test]
    fn old_settings_load_with_folder_feature_defaults() {
        // A settings.json from before folder faces and insights.
        let old = r#"{"dark": true, "theme": "", "view": "Details", "tile": 200.0, "pinned": ["/a"], "details_cols": [170.0, 150.0, 90.0]}"#;
        let s: Settings = serde_json::from_str(old).unwrap();
        assert_eq!(s.view, ViewMode::Details);
        assert_eq!(s.tile, 200.0);
        assert!(s.insights);
        assert_eq!(s.details_extra, vec![ExtraCol::FolderSize]);
        assert!(s.face_decks.rules.is_empty());
        assert!(s.share_networks.is_empty() && !s.share_networks_set);
        // And the new fields round-trip.
        let mut s = Settings::default();
        s.details_extra = vec![ExtraCol::Items, ExtraCol::TypeMix];
        s.extra_sort = Some((ExtraCol::Items, true));
        s.face_decks.set_rule("/v".into(), crate::faces::Reach::Down, vec![crate::faces::Face::Peek]);
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.details_extra, s.details_extra);
        assert_eq!(back.extra_sort, s.extra_sort);
        assert_eq!(back.face_decks, s.face_decks);
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("trees-settings-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn backups(d: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(d).unwrap().flatten().map(|e| e.path()).filter(|p| p.to_string_lossy().contains("settings.json.bad-")).collect()
    }

    #[test]
    fn one_bad_value_keeps_the_rest() {
        // Review D4 / hunt A A2: a newer build's enum value used to reset everything.
        let d = tmp_dir("lenient");
        let f = d.join("settings.json");
        let text = r#"{"dark": false, "view": "Columns", "tile": 222.0, "pinned": ["/a", "/b"],
            "details_extra": ["Items", "FutureCol", "TypeMix"], "treemap_orient": "Diagonal",
            "groups": [{"name": "Work", "paths": ["/w"]}, {"name": 5}],
            "share_key": "KEEPME123", "extra_sort": ["Bogus", true]}"#;
        std::fs::write(&f, text).unwrap();
        let (s, problem) = load_from(&f);
        assert!(!s.dark);
        assert_eq!(s.tile, 222.0);
        assert_eq!(s.pinned, vec![PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(s.share_key, "KEEPME123");
        assert_eq!(s.view, ViewMode::Grid, "unknown value -> default");
        assert_eq!(s.treemap_orient, Orient::Auto);
        assert_eq!(s.details_extra, vec![ExtraCol::Items, ExtraCol::TypeMix]);
        assert_eq!(s.groups, vec![Group { name: "Work".into(), paths: vec!["/w".into()] }]);
        assert_eq!(s.extra_sort, None);
        let problem = problem.expect("a note");
        assert!(problem.contains("view") && problem.contains("details_extra"), "{problem}");
        // The original is kept byte for byte, and a second bad load makes a second copy.
        let b = backups(&d);
        assert_eq!(b.len(), 1);
        assert_eq!(std::fs::read_to_string(&b[0]).unwrap(), text);
        let _ = load_from(&f);
        assert_eq!(backups(&d).len(), 2, "older copies are never overwritten");
        assert_eq!(std::fs::read_to_string(&b[0]).unwrap(), text);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn old_settings_get_columns_and_no_peek() {
        // From a build before movable columns and the peek toggle.
        let old = r#"{"details_cols": [200.0, 120.0, 80.0], "details_extra": ["FolderSize", "Items"]}"#;
        let mut s: Settings = serde_json::from_str(old).unwrap();
        assert!(!s.folder_peek, "the hover peek is off unless turned on (BUGS-wed #3)");
        s.fix_columns();
        let cols: Vec<crate::columns::Col> = s.details_columns.iter().map(|c| c.col).collect();
        use crate::columns::Col;
        assert_eq!(cols, [Col::Name, Col::Modified, Col::Type, Col::Size, Col::Items]);
        assert_eq!(s.details_columns[1].width, 200.0);
        // Hiding Items keeps the folder-sizes tick for older builds.
        crate::columns::toggle(&mut s.details_columns, Col::Items);
        s.sync_extra_from_columns();
        assert_eq!(s.details_extra, vec![ExtraCol::FolderSize]);
        // A saved order survives a round trip.
        crate::settings::move_item(&mut s.details_columns, 3, 0);
        let mut back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        back.fix_columns();
        assert_eq!(back.details_columns, s.details_columns);
    }

    #[test]
    fn a_one_off_launch_keeps_the_saved_tabs() {
        // Hunt A A3: `trees F:\folder` then close used to replace the saved tabs.
        let mut s = Settings::default();
        s.tabs = vec!["/a".into(), "/b".into(), "/c".into()];
        assert_eq!(s.tabs_on_exit(vec!["/x".into()]), vec![PathBuf::from("/x")], "a normal run saves what's open");
        s.keep_saved_tabs = true;
        assert_eq!(s.tabs_on_exit(vec!["/x".into()]).len(), 3);
        // And the flag itself is never written.
        assert!(!serde_json::to_string(&s).unwrap().contains("keep_saved_tabs"));
    }

    #[test]
    fn a_broken_file_is_kept_aside() {
        let d = tmp_dir("broken");
        let f = d.join("settings.json");
        std::fs::write(&f, r#"{"dark": false, "pinned": ["/a""#).unwrap();
        let (s, problem) = load_from(&f);
        assert!(s.dark, "defaults");
        assert!(problem.is_some());
        let b = backups(&d);
        assert_eq!(b.len(), 1);
        assert_eq!(std::fs::read_to_string(&b[0]).unwrap(), r#"{"dark": false, "pinned": ["/a""#);
        // A good file and a missing file say nothing and make no copies.
        std::fs::write(&f, r#"{"dark": false}"#).unwrap();
        assert!(load_from(&f).1.is_none());
        assert!(load_from(&d.join("nope.json")).1.is_none());
        assert_eq!(backups(&d).len(), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn menu_choices_load_from_old_files_and_round_trip() {
        // A 0.4.0 file has no `menu` or `pinned_tabs`.
        let s: Settings = serde_json::from_str(r#"{"dark": true, "tabs": ["/a"]}"#).unwrap();
        assert_eq!(s.menu, crate::ctxmenu::MenuPrefs::default());
        assert!(s.pinned_tabs.is_empty());
        let mut s = Settings::default();
        s.menu.move_key(0, 2);
        s.menu.pin_verb("7-Zip.Extract", "Extract &here");
        s.menu.native_first = true;
        s.pinned_tabs = vec!["/a".into()];
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.menu, s.menu);
        assert_eq!(back.pinned_tabs, s.pinned_tabs);
        // A newer build's menu field this one can't read keeps everything else.
        let d = tmp_dir("menu");
        let f = d.join("settings.json");
        std::fs::write(&f, r#"{"dark": false, "menu": {"order": ["copy"], "native_first": "sometimes"}, "pinned": ["/p"]}"#).unwrap();
        let (s, _) = load_from(&f);
        assert!(!s.dark);
        assert_eq!(s.pinned, vec![PathBuf::from("/p")]);
        assert_eq!(s.menu.order, vec!["copy".to_string()]);
        assert!(!s.menu.native_first);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn unknown_and_missing_fields_fall_back() {
        let s: Settings = serde_json::from_str(r#"{"dark": false, "future_field": 3}"#).unwrap();
        assert!(!s.dark);
        assert_eq!(s.tile, 168.0);
        let mut s = Settings::default();
        for i in 0..20 {
            s.remember_recent(std::path::Path::new(&format!("/d{i}")));
        }
        s.remember_recent(std::path::Path::new("/d5"));
        assert_eq!(s.recent.len(), 12);
        assert_eq!(s.recent[0], PathBuf::from("/d5"));
    }
}
