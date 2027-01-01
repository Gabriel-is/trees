//! trees' own right-click menu, as data: which items there are, when each
//! one applies, and the user's order, hidden items and pinned Windows menu
//! verbs (BUGS-wed #6). The drawing is in browser.rs (`fallback_menu`); this
//! file is pure so the ordering rules are tested.
//!
//! Everything is stored by string id, so a settings.json from a newer trees
//! with an item this build doesn't know still loads (the id is skipped).

use serde::{Deserialize, Serialize};

/// A built-in item of trees' menu for files and folders.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Item {
    Open,
    OpenNewTab,
    OpenInScrub,
    OpenWith,
    AskClaude,
    Tags,
    Shelf,
    TreeMap,
    Subtree,
    Analyze,
    Compress,
    ShareLink,
    SendTo,
    Terminal,
    Pin,
    Cut,
    Copy,
    CopyPath,
    Rename,
    Recycle,
    DeleteForever,
    Properties,
    Info,
    /// The Windows menu, with every shell extension ("Show more options").
    MoreOptions,
}

/// Items that belong together; a line goes between groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Open,
    Trees,
    Share,
    Folder,
    /// Pinned Windows menu verbs.
    Shell,
    Clipboard,
    Edit,
    About,
}

impl Item {
    /// The default order.
    pub const ALL: [Item; 24] = [
        Item::Open,
        Item::OpenNewTab,
        Item::OpenInScrub,
        Item::OpenWith,
        Item::AskClaude,
        Item::Tags,
        Item::Shelf,
        Item::TreeMap,
        Item::Subtree,
        Item::Analyze,
        Item::Compress,
        Item::ShareLink,
        Item::SendTo,
        Item::Terminal,
        Item::Pin,
        Item::Cut,
        Item::Copy,
        Item::CopyPath,
        Item::Rename,
        Item::Recycle,
        Item::DeleteForever,
        Item::Properties,
        Item::Info,
        Item::MoreOptions,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Item::Open => "open",
            Item::OpenNewTab => "open_new_tab",
            Item::OpenInScrub => "open_in_scrub",
            Item::OpenWith => "open_with",
            Item::AskClaude => "ask_claude",
            Item::Tags => "tags",
            Item::Shelf => "shelf",
            Item::TreeMap => "tree_map",
            Item::Subtree => "subtree",
            Item::Analyze => "analyze",
            Item::Compress => "compress",
            Item::ShareLink => "share_link",
            Item::SendTo => "send_to",
            Item::Terminal => "terminal",
            Item::Pin => "pin",
            Item::Cut => "cut",
            Item::Copy => "copy",
            Item::CopyPath => "copy_path",
            Item::Rename => "rename",
            Item::Recycle => "recycle",
            Item::DeleteForever => "delete_forever",
            Item::Properties => "properties",
            Item::Info => "info",
            Item::MoreOptions => "more_options",
        }
    }

    pub fn from_id(id: &str) -> Option<Item> {
        Item::ALL.into_iter().find(|i| i.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            Item::Open => "Open",
            Item::OpenNewTab => "Open in new tab",
            Item::OpenInScrub => "Open in scrub",
            Item::OpenWith => "Open with…",
            Item::AskClaude => "Ask Claude about this",
            Item::Tags => "Tags…",
            Item::Shelf => "Put on shelf",
            Item::TreeMap => "Tree map",
            Item::Subtree => "Open whole subtree",
            Item::Analyze => "Analyze (what's using space)",
            Item::Compress => "Compression estimate",
            Item::ShareLink => "Copy share link",
            Item::SendTo => "Send to trees",
            Item::Terminal => "Open terminal here",
            Item::Pin => "Pin to sidebar",
            Item::Cut => "Cut",
            Item::Copy => "Copy",
            Item::CopyPath => "Copy path",
            Item::Rename => "Rename",
            Item::Recycle => "Move to the Recycle Bin",
            Item::DeleteForever => "Delete permanently",
            Item::Properties => "Properties",
            Item::Info => "Info",
            Item::MoreOptions => "More options (Windows menu)",
        }
    }

    pub fn shortcut(self) -> &'static str {
        match self {
            Item::Open => "Enter",
            Item::Cut => "Ctrl+X",
            Item::Copy => "Ctrl+C",
            Item::CopyPath => "Ctrl+Shift+C",
            Item::Rename => "F2",
            Item::Recycle => "Del",
            Item::DeleteForever => "Shift+Del",
            Item::Properties => "Alt+Enter",
            Item::Info => "Shift+right-click",
            Item::MoreOptions => "Alt+right-click",
            _ => "",
        }
    }

    pub fn group(self) -> Group {
        match self {
            Item::Open | Item::OpenNewTab | Item::OpenInScrub | Item::OpenWith => Group::Open,
            Item::AskClaude | Item::Tags | Item::Shelf | Item::TreeMap | Item::Subtree | Item::Analyze | Item::Compress => Group::Trees,
            Item::ShareLink | Item::SendTo => Group::Share,
            Item::Terminal | Item::Pin => Group::Folder,
            Item::Cut | Item::Copy | Item::CopyPath => Group::Clipboard,
            Item::Rename | Item::Recycle | Item::DeleteForever => Group::Edit,
            Item::Properties | Item::Info | Item::MoreOptions => Group::About,
        }
    }

    /// "More options" always stays: it's the way to everything Windows adds.
    pub fn can_hide(self) -> bool {
        self != Item::MoreOptions
    }

    /// Whether the item makes sense for what was right-clicked.
    pub fn applies(self, c: &Ctx) -> bool {
        if c.n == 0 {
            return false;
        }
        match self {
            Item::Open | Item::AskClaude | Item::Tags | Item::Shelf | Item::Compress | Item::Cut | Item::Copy | Item::CopyPath | Item::Rename | Item::Recycle | Item::DeleteForever | Item::Info => true,
            Item::OpenNewTab | Item::Terminal | Item::Pin => c.first_dir,
            Item::OpenInScrub => c.first_video && c.scrub,
            Item::OpenWith => c.windows && c.n == 1 && !c.first_dir,
            Item::TreeMap | Item::Subtree | Item::Analyze => c.n == 1 && c.first_dir,
            Item::ShareLink | Item::SendTo => c.n == 1 && !c.first_dir,
            Item::Properties => c.windows,
            Item::MoreOptions => c.windows && c.native_ok,
        }
    }
}

/// What the menu is for.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ctx {
    /// How many items were right-clicked.
    pub n: usize,
    /// The first of them is a folder.
    pub first_dir: bool,
    /// The first of them is a video.
    pub first_video: bool,
    /// scrub is installed.
    pub scrub: bool,
    /// On Windows (the shell's menu, Properties, Open with).
    pub windows: bool,
    /// The Windows menu can show these (one folder, not too many; shell::native_menu_ok).
    pub native_ok: bool,
}

/// A Windows menu verb kept in trees' menu, by its canonical verb ("open",
/// "7-Zip.Extract"...) and the label it had in the Windows menu.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PinnedVerb {
    pub verb: String,
    pub label: String,
}

/// The user's menu choices (settings.json `menu`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuPrefs {
    /// Ids in the order to show them (built-ins by `Item::id`, pinned verbs as
    /// `verb:<verb>`). Anything missing goes in at its default place.
    pub order: Vec<String>,
    /// Ids not to show.
    pub hidden: Vec<String>,
    pub verbs: Vec<PinnedVerb>,
    /// Right-click opens the Windows menu (with trees' items on top), as
    /// before 0.4.1. Off: trees' own menu, with the Windows one under
    /// "More options" and Alt+right-click.
    pub native_first: bool,
}

/// One entry of the menu, before applicability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Item(Item),
    /// Index into `MenuPrefs::verbs`.
    Verb(usize),
}

/// What gets drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    Item(Item),
    Verb(usize),
    Separator,
}

pub fn verb_id(verb: &str) -> String {
    format!("verb:{verb}")
}

impl MenuPrefs {
    pub fn key_id(&self, k: &Key) -> String {
        match k {
            Key::Item(i) => i.id().to_string(),
            Key::Verb(v) => verb_id(&self.verbs[*v].verb),
        }
    }

    fn key_of(&self, id: &str) -> Option<Key> {
        if let Some(v) = id.strip_prefix("verb:") {
            return self.verbs.iter().position(|p| p.verb == v).map(Key::Verb);
        }
        Item::from_id(id).map(Key::Item)
    }

    /// Every item and pinned verb in the user's order. Ids this build doesn't
    /// know (or verbs no longer pinned) are skipped; items the saved order
    /// doesn't have yet (new in this version) go in right after the item
    /// before them in the default order; pinned verbs not placed go just
    /// before "More options".
    pub fn ordered(&self) -> Vec<Key> {
        let mut out: Vec<Key> = Vec::new();
        for id in &self.order {
            if let Some(k) = self.key_of(id) {
                if !out.contains(&k) {
                    out.push(k);
                }
            }
        }
        for (i, item) in Item::ALL.iter().enumerate() {
            let k = Key::Item(*item);
            if out.contains(&k) {
                continue;
            }
            // After the nearest earlier default item that is placed, else first.
            let at = Item::ALL[..i].iter().rev().find_map(|prev| out.iter().position(|x| *x == Key::Item(*prev))).map(|p| p + 1).unwrap_or(0);
            out.insert(at, k);
        }
        for v in 0..self.verbs.len() {
            let k = Key::Verb(v);
            if !out.contains(&k) {
                let at = out.iter().position(|x| *x == Key::Item(Item::MoreOptions)).unwrap_or(out.len());
                out.insert(at, k);
            }
        }
        out
    }

    pub fn is_hidden(&self, k: &Key) -> bool {
        if let Key::Item(i) = k {
            if !i.can_hide() {
                return false;
            }
        }
        let id = self.key_id(k);
        self.hidden.iter().any(|h| *h == id)
    }

    pub fn set_hidden(&mut self, k: &Key, hide: bool) {
        let id = self.key_id(k);
        self.hidden.retain(|h| *h != id);
        if hide {
            self.hidden.push(id);
        }
    }

    /// Move the item at `from` to `to` in [`Self::ordered`] and save the
    /// whole order (so later defaults can't shuffle it).
    pub fn move_key(&mut self, from: usize, to: usize) {
        let mut keys = self.ordered();
        crate::settings::move_item(&mut keys, from, to);
        self.order = keys.iter().map(|k| self.key_id(k)).collect();
    }

    pub fn reset(&mut self) {
        self.order.clear();
        self.hidden.clear();
    }

    pub fn is_pinned(&self, verb: &str) -> bool {
        self.verbs.iter().any(|v| v.verb == verb)
    }

    pub fn pin_verb(&mut self, verb: &str, label: &str) {
        if verb.is_empty() || self.is_pinned(verb) {
            return;
        }
        self.verbs.push(PinnedVerb { verb: verb.to_string(), label: clean_label(label) });
    }

    pub fn unpin_verb(&mut self, verb: &str) {
        let id = verb_id(verb);
        self.verbs.retain(|v| v.verb != verb);
        self.order.retain(|o| *o != id);
        self.hidden.retain(|o| *o != id);
    }

    /// The menu for `c`: shown items in order, a line between groups, no
    /// line first, last or twice.
    pub fn layout(&self, c: &Ctx) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut last: Option<Group> = None;
        for k in self.ordered() {
            if self.is_hidden(&k) {
                continue;
            }
            let (row, group) = match k {
                Key::Item(i) => {
                    if !i.applies(c) {
                        continue;
                    }
                    (Row::Item(i), i.group())
                }
                Key::Verb(v) => {
                    if !(c.windows && c.native_ok && c.n > 0) {
                        continue;
                    }
                    (Row::Verb(v), Group::Shell)
                }
            };
            if last.is_some_and(|g| g != group) {
                rows.push(Row::Separator);
            }
            last = Some(group);
            rows.push(row);
        }
        rows
    }
}

/// A Windows menu label without its accelerator ("&Open" → "Open", "&&" → "&")
/// and anything after a tab (a shortcut).
pub fn clean_label(s: &str) -> String {
    let s = s.split('\t').next().unwrap_or("");
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '&' {
            if it.peek() == Some(&'&') {
                out.push('&');
                it.next();
            }
            continue;
        }
        out.push(c);
    }
    out.trim().to_string()
}

/// For de-duplicating a Windows menu (hunt A B3: File Locksmith and
/// PowerRename listed twice): the positions of items whose label repeats an
/// earlier one, plus separators left doubled, leading or trailing by that.
/// `items` are (is_separator, label) top to bottom; `also` are positions to
/// drop anyway (trees' own "Open in trees", the stale "Open in sift").
pub fn duplicate_positions(items: &[(bool, String)], also: &[usize]) -> Vec<usize> {
    let mut seen = std::collections::HashSet::new();
    let mut gone: Vec<bool> = (0..items.len()).map(|i| also.contains(&i)).collect();
    for (i, (sep, label)) in items.iter().enumerate() {
        if *sep || gone[i] {
            continue;
        }
        let key = clean_label(label).to_lowercase();
        if key.is_empty() {
            continue;
        }
        if !seen.insert(key) {
            gone[i] = true;
        }
    }
    // Separators: drop one that follows another kept separator, or nothing.
    let mut prev_sep = true; // at the top, a separator is "leading"
    for (i, (sep, _)) in items.iter().enumerate() {
        if gone[i] {
            continue;
        }
        if *sep {
            if prev_sep {
                gone[i] = true;
            } else {
                prev_sep = true;
            }
        } else {
            prev_sep = false;
        }
    }
    // A trailing separator.
    if let Some(last) = (0..items.len()).rev().find(|&i| !gone[i]) {
        if items[last].0 {
            gone[last] = true;
        }
    }
    (0..items.len()).filter(|&i| gone[i]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file() -> Ctx {
        Ctx { n: 1, first_dir: false, first_video: false, scrub: false, windows: true, native_ok: true }
    }

    fn items(rows: &[Row]) -> Vec<Item> {
        rows.iter().filter_map(|r| if let Row::Item(i) = r { Some(*i) } else { None }).collect()
    }

    #[test]
    fn ids_round_trip_and_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for i in Item::ALL {
            assert_eq!(Item::from_id(i.id()), Some(i));
            assert!(seen.insert(i.id()));
            assert!(!i.label().is_empty());
        }
        assert_eq!(Item::from_id("nope"), None);
    }

    #[test]
    fn default_order_is_all_items() {
        let p = MenuPrefs::default();
        let o = p.ordered();
        assert_eq!(o.len(), Item::ALL.len());
        assert_eq!(o[0], Key::Item(Item::Open));
        assert_eq!(*o.last().unwrap(), Key::Item(Item::MoreOptions));
    }

    #[test]
    fn saved_order_is_kept_and_new_items_slot_in() {
        // An older build's full order, Rename moved first, without "open_with"
        // (new since), plus an unknown id and a repeat.
        let mut p = MenuPrefs::default();
        p.order = vec!["rename".into(), "future_thing".into()];
        p.order.extend(Item::ALL.iter().filter(|i| !matches!(i, Item::Rename | Item::OpenWith)).map(|i| i.id().to_string()));
        p.order.push("open".into());
        let o = p.ordered();
        assert_eq!(o.len(), Item::ALL.len(), "every item once");
        assert_eq!(o[0], Key::Item(Item::Rename), "the user's order is kept");
        assert_eq!(o[1], Key::Item(Item::Open));
        // The new item goes right after its default predecessor.
        let pos = |k: Item| o.iter().position(|x| *x == Key::Item(k)).unwrap();
        assert_eq!(pos(Item::OpenWith), pos(Item::OpenInScrub) + 1);
        // Only "open" saved: the rest follow in default order after it.
        p.order = vec!["open".into()];
        assert_eq!(p.ordered(), MenuPrefs::default().ordered());
    }

    #[test]
    fn move_saves_the_full_order() {
        let mut p = MenuPrefs::default();
        p.move_key(0, 3);
        let o = p.ordered();
        assert_eq!(o[3], Key::Item(Item::Open));
        assert_eq!(p.order.len(), Item::ALL.len());
        p.reset();
        assert_eq!(p.ordered()[0], Key::Item(Item::Open));
    }

    #[test]
    fn hidden_items_drop_out_but_more_options_stays() {
        let mut p = MenuPrefs::default();
        p.set_hidden(&Key::Item(Item::AskClaude), true);
        p.set_hidden(&Key::Item(Item::MoreOptions), true);
        let rows = p.layout(&file());
        let it = items(&rows);
        assert!(!it.contains(&Item::AskClaude));
        assert!(it.contains(&Item::MoreOptions), "can't hide the way to Windows' items");
        p.set_hidden(&Key::Item(Item::AskClaude), false);
        assert!(items(&p.layout(&file())).contains(&Item::AskClaude));
    }

    #[test]
    fn items_apply_to_what_was_clicked() {
        let p = MenuPrefs::default();
        let f = items(&p.layout(&file()));
        assert!(f.contains(&Item::ShareLink) && f.contains(&Item::OpenWith));
        assert!(!f.contains(&Item::TreeMap) && !f.contains(&Item::OpenNewTab));
        let dir = Ctx { first_dir: true, ..file() };
        let d = items(&p.layout(&dir));
        assert!(d.contains(&Item::TreeMap) && d.contains(&Item::OpenNewTab) && d.contains(&Item::Terminal));
        assert!(!d.contains(&Item::ShareLink));
        let many = Ctx { n: 3, first_dir: true, ..file() };
        assert!(!items(&p.layout(&many)).contains(&Item::TreeMap));
        // A search over several folders: no Windows menu.
        let spread = Ctx { native_ok: false, ..file() };
        assert!(!items(&p.layout(&spread)).contains(&Item::MoreOptions));
        let video = Ctx { first_video: true, scrub: true, ..file() };
        assert!(items(&p.layout(&video)).contains(&Item::OpenInScrub));
        assert!(p.layout(&Ctx::default()).is_empty());
        // Not on Windows: no Properties, Open with or Windows menu.
        let linux = Ctx { windows: false, ..file() };
        let l = items(&p.layout(&linux));
        assert!(!l.contains(&Item::Properties) && !l.contains(&Item::OpenWith) && !l.contains(&Item::MoreOptions));
    }

    #[test]
    fn separators_only_between_groups() {
        let p = MenuPrefs::default();
        for c in [file(), Ctx { first_dir: true, ..file() }, Ctx { n: 4, ..file() }] {
            let rows = p.layout(&c);
            assert_ne!(rows.first(), Some(&Row::Separator));
            assert_ne!(rows.last(), Some(&Row::Separator));
            assert!(rows.windows(2).all(|w| !(w[0] == Row::Separator && w[1] == Row::Separator)));
        }
        let rows = p.layout(&file());
        // Open group, then a line, then Ask Claude.
        let i = rows.iter().position(|r| *r == Row::Item(Item::AskClaude)).unwrap();
        assert_eq!(rows[i - 1], Row::Separator);
    }

    #[test]
    fn pinned_verbs_go_before_more_options_and_can_move() {
        let mut p = MenuPrefs::default();
        p.pin_verb("7-Zip.Extract", "E&xtract here\tCtrl+E");
        p.pin_verb("7-Zip.Extract", "again");
        p.pin_verb("", "empty");
        assert_eq!(p.verbs, vec![PinnedVerb { verb: "7-Zip.Extract".into(), label: "Extract here".into() }]);
        let o = p.ordered();
        let at = o.iter().position(|k| *k == Key::Verb(0)).unwrap();
        assert_eq!(o[at + 1], Key::Item(Item::MoreOptions));
        let rows = p.layout(&file());
        assert!(rows.contains(&Row::Verb(0)));
        // Not where the Windows menu can't go.
        assert!(!p.layout(&Ctx { native_ok: false, ..file() }).contains(&Row::Verb(0)));
        // Moved to the top, it stays there; hidden, it goes.
        p.move_key(at, 0);
        assert_eq!(p.ordered()[0], Key::Verb(0));
        assert_eq!(p.layout(&file())[0], Row::Verb(0));
        p.set_hidden(&Key::Verb(0), true);
        assert!(!p.layout(&file()).contains(&Row::Verb(0)));
        p.unpin_verb("7-Zip.Extract");
        assert!(p.verbs.is_empty() && !p.order.iter().any(|o| o.starts_with("verb:")) && p.hidden.is_empty());
        assert_eq!(p.ordered().len(), Item::ALL.len());
    }

    #[test]
    fn old_and_odd_settings_load() {
        let p: MenuPrefs = serde_json::from_str(r#"{"order": ["copy", 5], "future": true}"#).unwrap_or_default();
        // A bad value in the list fails the whole struct: the default stands in (settings.rs salvages per item).
        assert_eq!(p, MenuPrefs::default());
        let p: MenuPrefs = serde_json::from_str(r#"{"order": ["copy"], "verbs": [{"verb": "x"}]}"#).unwrap();
        assert_eq!(p.order, vec!["copy".to_string()]);
        assert_eq!(p.verbs[0].label, "");
        let back: MenuPrefs = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn labels_lose_accelerators() {
        assert_eq!(clean_label("&Open"), "Open");
        assert_eq!(clean_label("Save && quit"), "Save & quit");
        assert_eq!(clean_label("Pro&perties\tAlt+Enter"), "Properties");
        assert_eq!(clean_label("  Unlock with File Locksmith "), "Unlock with File Locksmith");
    }

    #[test]
    fn duplicate_menu_entries_go() {
        let m = |v: &[(bool, &str)]| v.iter().map(|(s, l)| (*s, l.to_string())).collect::<Vec<_>>();
        // Hunt A B3's menu, roughly.
        let menu = m(&[
            (false, "&Open"),
            (true, ""),
            (false, "Unlock with File Locksmith"),
            (false, "Rename with PowerRename"),
            (true, ""),
            (false, "Unlock with File &Locksmith"),
            (false, "Rename with PowerRename"),
            (true, ""),
            (false, "Properties"),
        ]);
        // Both repeats go, and one of the two lines left side by side.
        assert_eq!(duplicate_positions(&menu, &[]), vec![5, 6, 7]);
        assert!(duplicate_positions(&m(&[(false, "a"), (false, "b")]), &[]).is_empty());
        // Leading, trailing and doubled separators.
        assert_eq!(duplicate_positions(&m(&[(true, ""), (false, "a"), (true, ""), (true, ""), (false, "b"), (true, "")]), &[]), vec![0, 3, 5]);
        // Items without text (owner-drawn) are never treated as repeats.
        assert!(duplicate_positions(&m(&[(false, ""), (false, "")]), &[]).is_empty());
        // "Open in sift" alone between two lines: it goes, and so does one line.
        let menu = m(&[(false, "Open"), (true, ""), (false, "Open in sift"), (true, ""), (false, "Copy")]);
        assert_eq!(duplicate_positions(&menu, &[2]), vec![2, 3]);
    }
}
