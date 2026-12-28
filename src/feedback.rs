//! "Test & feedback": a built-in checklist of things to try, with a result
//! and a note per item, plus free-form notes (bugs, requests, ideas).
//! Everything saves as you type to feedback.json in trees' config folder,
//! and turns into one Markdown report to copy, save, or open as a GitHub issue.

use std::path::PathBuf;

use eframe::egui::{self, vec2, Color32, RichText};
use serde::{Deserialize, Serialize};

use crate::theme::Theme;

pub const ISSUES_URL: &str = "https://github.com/Gabriel-is/trees/issues/new";

/// (area, [(id, what to try)]). Ids stay stable so saved results survive edits to the wording.
pub const CHECKLIST: &[(&str, &[(&str, &str)])] = &[
    ("Getting started", &[
        ("start", "trees opens without errors and shows your home folder (or the folder you opened it with)"),
        ("mpv", "Video previews work (if not, the Help menu says libmpv is missing)"),
        ("restore", "Close and reopen: your tabs, view, sidebar width and theme come back"),
    ]),
    ("Browsing", &[
        ("nav", "Double-click folders, then Back / Forward / Up (buttons, Alt+arrows, Backspace, mouse side buttons)"),
        ("crumbs", "Click a breadcrumb to jump up; click the empty part of the address bar and type a path (also %APPDATA%, ~, shell:downloads)"),
        ("thispc", "This PC shows every drive with free space; clicking one opens it"),
        ("sidebar", "Sidebar places, drives and pinned folders open on click; middle-click opens a new tab"),
        ("views", "Switch thumbnails / details; Ctrl+wheel resizes thumbnails; details columns sort and resize"),
        ("hidden", "Eye button shows and hides hidden files; View → File name extensions toggles them"),
        ("live", "Make, rename or delete a file in another app: the folder updates by itself"),
        ("big", "Open a folder with thousands of files: scrolling stays smooth"),
    ]),
    ("Selecting", &[
        ("click", "Click, Ctrl+click and Shift+click select like Explorer"),
        ("band", "Drag on empty space to rubber-band select"),
        ("keys", "Arrow keys, Home/End, PageUp/Down move; Shift extends; Ctrl+A selects all"),
        ("typeahead", "Type the start of a name to jump to it"),
    ]),
    ("File operations", &[
        ("copy", "Ctrl+C / Ctrl+X / Ctrl+V copy and move, with a progress bar and Cancel"),
        ("explorer-clip", "Copy in trees, paste in Explorer, and the other way round"),
        ("conflict", "Paste where a file already exists: Replace / Keep both / Skip work"),
        ("drag", "Drag files onto a folder, a breadcrumb or the sidebar to move (hold Ctrl to copy)"),
        ("drop-in", "Drag files from Explorer or the desktop into trees: they're copied here"),
        ("rename", "F2 renames in place (name selected without the extension); Esc cancels"),
        ("new", "Ctrl+Shift+N makes a new folder ready to rename"),
        ("recycle", "Delete sends to the Recycle Bin; Shift+Delete asks, then deletes for good"),
        ("undo", "Ctrl+Z (or Undo in the toast) undoes rename, move, copy, new folder and delete"),
    ]),
    ("Video previews (the Scrub part)", &[
        ("hover", "Rest the mouse on a video thumbnail: it starts playing after a moment"),
        ("hops", "The hover preview hops through the video on its own"),
        ("sound", "Speaker button on a playing tile (or M) turns sound on and off; the choice sticks"),
        ("skim", "Shift+mouse wheel on a playing video skims through it"),
        ("bar", "Click or drag the thin bar at the bottom of a playing tile to seek"),
        ("details-pop", "In details view, hovering a video shows a floating preview"),
        ("pane", "Select a video: the preview pane plays it with play/pause, seek, volume (Space plays/pauses)"),
        ("info", "Shift+right-click any file: an info card with size, dates, and length/resolution/codecs for videos"),
        ("scrub", "\"Open in scrub\" shows up for videos when scrub is installed, and works"),
        ("durations", "Video tiles show their length"),
    ]),
    ("Explorer integration (Windows)", &[
        ("menu", "Right-click shows trees' own menu in the current theme; More options (or Alt+right-click) opens the real Explorer menu, including 7-Zip, Send to, Open with, Share and so on, with nothing listed twice"),
        ("menu-custom", "View → Right-click menu… hides, reorders and pins items (also commands from the Windows menu); the choices stick after a restart"),
        ("drag-out", "Drag files out of trees onto Explorer, the desktop, a browser's upload box or Discord: they arrive there, and clicking in trees afterwards works normally"),
        ("submenus", "Submenus in that menu (Send to, Open with, 7-Zip) open and work"),
        ("bgmenu", "Right-click on empty space shows the folder menu (Paste, New folder...); its More options or Shift+right-click opens Explorer's (View, New ›...)"),
        ("thumbs", "Thumbnails look like Explorer's (PDFs, Office files, apps, images)"),
        ("props", "Alt+Enter or Properties opens the Windows Properties dialog"),
        ("openwith", "Open with… lets you pick an app"),
        ("terminal", "File → Open terminal here opens Windows Terminal (or cmd) in that folder"),
        ("bin", "Sidebar → Recycle Bin opens it"),
    ]),
    ("Search and tabs", &[
        ("filter", "Typing in the search box filters this folder as you type"),
        ("deep", "Type in the search box in a folder: this folder and all its subfolders are searched as you type; results stream in, this folder's first"),
        ("scope", "The folder button inside the search box switches to Everywhere (every drive) and back; the suggestions list has the same two choices"),
        ("tokens", "Filters work and combine: type:video, ext:mp4, size:>1gb, size:<10mb, modified:<7d, modified:<30m (minutes), modified:<6mo (months), modified:2026, tag:<name>, fav, in:<folder>, \"a phrase\", -word"),
        ("tokenhints", "Typing ty, size: or tag: suggests the rest; Tab or a click takes it, arrows pick; a filter it can't read says so"),
        ("tabs", "Ctrl+T new tab, Ctrl+W close, Ctrl+Tab switch; middle-click a folder or tab"),
        ("tab-menu", "Drag a tab to reorder; right-click a tab: Duplicate, Pin (stays first, survives a restart), Close others / to the right; many tabs shrink to fit"),
        ("pcsearch", "On This PC, type in the search box: every drive is searched as you type; the second search is instant (status bar shows the time)"),
        ("libraries", "Sidebar → Libraries → All videos: every video on the PC; the folder chips at the top narrow it down"),
        ("pins", "Drag pinned folders to reorder them; + under Groups saves the open tabs, clicking the group reopens them all"),
    ]),
    ("What's using space", &[
        ("scan", "Pick a drive: the scan shows progress and can be stopped"),
        ("map", "The ring map: hover shows sizes, click a ring to go in, click the middle to go back"),
        ("list", "The list beside the map matches it; right-click → Move to Recycle Bin removes it from the map"),
        ("types", "\"By type\" splits space into movies, TV, games, code, photos and so on, and the numbers look right"),
        ("time", "\"Over time\" shows space added per month; scan again another day and it shows what grew"),
        ("clean", "\"Get space back\" suggests sensible things (build junk, caches, duplicates, old installers, Recycle Bin)"),
        ("largest", "\"Largest files\" lists the biggest files; videos preview on hover"),
        ("speed", "How long does a full scan of your biggest drive take? (put the time in the note)"),
        ("cached", "Leave the space screen and come back (or restart trees): the last scan shows at once and updates behind it"),
        ("dupes", "Get space back → Likely duplicates: every copy is listed; \"Show all copies\" opens them side by side; Back returns here"),
    ]),
    ("Folders that say something", &[
        ("faces", "In thumbnails view, folders show a face (size, type mix, thumbnails, last change, what it is) instead of a plain folder; the plain folder only shows while it's being counted"),
        ("faceflip", "Shift+wheel over a folder flips through its faces (dots under it show which); Shift+click on the face steps to the next one without selecting"),
        ("facekinds", "A git repo shows its branch, a photo or video folder opens on thumbnails, a code folder on what it is: the first face fits the folder"),
        ("decks", "View → Folder faces…: change a kind's deck (add, remove, reorder), add a rule for this folder (from here down / up / just here), and it sticks after a restart"),
        ("peek", "Folders show a plain tooltip; turn on View → Folder peek on hover, then rest the mouse on a folder (thumbnails or details): after a moment its size, type strip and first few items pop up"),
        ("cols", "Details view: right-click the header to turn on Items, Subfolders, Newest inside and Type mix; folder sizes fill the Size column; clicking those headers sorts by them"),
        ("insights", "With nothing selected, the right pane shows the folder you're in: size, a type ring (by size / by count), activity, biggest items (click to go there), recent changes"),
        ("insightslive", "Add or delete a file in the open folder from another app: \"Just now\" in the insights updates by itself"),
        ("insightscopy", "Each insights card has Copy (readable text) and Copy for agents (JSON); both paste something sensible"),
        ("insightstoggle", "Ctrl+I or View → Folder insights turns the panel off and on; it stays that way after a restart"),
        ("foldercpu", "Browsing a big drive with faces on stays smooth and CPU stays low; scrolling fast doesn't pile up work"),
    ]),
    ("Tree map, subtree and compression", &[
        ("treemap", "Right-click a folder → Tree map (in the Explorer menu and trees' own): folders and files as cards joined by lines as thick as their size, colored by type"),
        ("treemapzoom", "Click a folder card to open or close it; double-click to go in; the path at the top goes back out; drag pans, Ctrl+wheel zooms; hover shows size, share, type and last change"),
        ("treemaplist", "A folder with many children shows its biggest few, then \"+N more\": click it for a list card (wheel scrolls it), + on a row makes it a card"),
        ("treemaporient", "Down / Across / Auto: Down is a hanging tree in columns that scrolls down, Across grows left to right; Auto picks one; the choice is kept"),
        ("treemaplines", "Lines: Curved, Rounded (default) and Straight all read well in both directions; lines never cross; the choice is kept"),
        ("treemaproom", "A wide window shows wider cards, more children and more levels; a small one compact cards; resizing re-lays out once you stop, keeping what you opened"),
        ("treemapcount", "By size / By count changes line thickness and colors; colors follow the legend"),
        ("treemapreclaim", "Build junk, caches and duplicates are outlined; select one, Move to Recycle Bin… asks first, and Ctrl+Z brings it back"),
        ("treemapscan", "A tree map of a folder with no space scan measures it first (with Stop), then opens; the next time it opens at once"),
        ("subtree", "Right-click a folder → Open whole subtree: a new tab with every file below it; the box filters it, columns sort it, the folder chips narrow it"),
        ("analyze", "Right-click a folder → Analyze opens What's using space for that folder"),
        ("compress", "Right-click files or a folder → Compression estimate: a small window estimates the saving (video, photos and archives are skipped); Cancel and closing stop it"),
        ("compresscard", "The insights panel and the tree map's side panel have a Compression estimate with Estimate, Copy and Copy for agents"),
    ]),
    ("Tags (shared with scrub)", &[
        ("tagpicker", "Right-click a file → Tags…: type a new tag and press Enter, or tick an existing one. Works on many files at once"),
        ("tagchips", "Select a tagged file: its tags show as chips under its name in the preview pane; × removes one"),
        ("tagsidebar", "Sidebar → Tags: click a tag to list every file with it, wherever it is. Drop files on a tag to tag them"),
        ("tagscrub", "Tag a video in trees, then open scrub: the same tag is there (and the other way round)"),
    ]),
    ("Claude", &[
        ("askclaude", "Right-click a file → Ask Claude about this: a Claude chat opens, already told what the file is"),
        ("mcp", "Tools → Connect trees to Claude (MCP), paste the command in a terminal: Claude Code can then search your files"),
        ("mcpanalysis", "With trees connected, ask Claude to sum up a folder, show its tree map, what's using space, a compression estimate and your tags: it answers from trees (folder_summary, tree_map, disk_usage, compression_estimate, labels) and changes nothing"),
        ("agentcopies", "Copy and Copy for agents sit in the same place everywhere analysis shows: insights cards, the tree map panel, the space summary, Get space back, search results (status bar) and compression estimates"),
        ("agentjson", "Copy for agents pastes JSON with kind, path, generated, trees_version and data; Copy pastes tidy text with a heading and bullets"),
    ]),
    ("Easter eggs", &[
        ("eggwin98", "Type theme:win98 in the search box: teal and grey, every folder a chunky yellow pixel folder, faces gone, a toast pokes fun, and the banner says what the folder hides"),
        ("eggnoir", "theme:noir: black and white, folders are manila case files stamped CLASSIFIED in red"),
        ("eggpixel", "theme:nes and theme:snes: 8-bit and 16-bit palettes with pixel folders"),
        ("eggleave", "theme:off, Esc in an empty search box, or the banner's Back to the future all bring the normal theme back with faces"),
        ("eggkept", "Restart trees while wearing one: it comes back; found ones are listed under View → Theme → Found"),
    ]),
    ("Sharing on the home network", &[
        ("shareoff", "Out of the box sharing is off: Tools → Share on home network is unticked, and no link or phone page opens from another device"),
        ("shareon", "Tick Tools → Share on home network: Tools → Shared links says \"on at http://<address>:<port>\"; it stays on after a restart"),
        ("sharelink", "Right-click a file → Copy share link (Explorer menu and trees' own): paste it on another computer or phone on the Wi-Fi; the page shows the name and size and Download gets the whole file"),
        ("sharebig", "Share a big file (several GB): the download runs at network speed, trees' memory stays flat, and a browser can pause and resume it"),
        ("sharelist", "Tools → Shared links lists each link with its file, download count and time left; Revoke stops it at once (the page says the link has ended)"),
        ("sharefolder", "Right-click a folder: no Copy share link (only single files are shared)"),
        ("sendto", "With trees 0.4.1 or newer sharing on two computers, right-click a file → Send to trees lists the other one; the first time both show the same code and wait for Pair (take a minute before pressing it on the second one), then Accept / Decline shows there with the sender, name and size"),
        ("sendrecv", "Accept: progress shows in the status bar, the file lands in Downloads (a new name if one exists), and Show in folder selects it"),
        ("sendresume", "Stop a big receive halfway (or turn Wi-Fi off), then Resume: it carries on from where it stopped instead of starting over; closing trees mid-way leaves it paused in Shared links"),
        ("passon", "A received file's Pass it on (status bar or Shared links) sends it to another trees"),
        ("sendkey", "Tools → Shared links → Use a key refuses keys that are easy to guess (1234567890, PASSWORD123) and says why"),
        ("sharenet", "With sharing on, join another network (a phone hotspot): trees says sharing is paused there and nothing answers; Share on this network too turns it on; back home it carries on by itself"),
        ("phone", "Tools → Phone shows a QR code; the phone's camera opens a page that uploads files into Downloads (with progress) and lists what's shared"),
        ("phonekey", "A scanned code works once and for a few minutes: opening the same link on a second phone asks to scan again. Tools → Shared links lists signed-in phones; Forget (or Phone → New code, for all) signs them out at once"),
    ]),
    ("Install and updates", &[
        ("installer", "trees-…-setup.exe installs without asking for admin; trees is in the Start menu, and right-click a folder → Open in trees works"),
        ("autoupdate", "When a newer version is out, the status bar says \"Restart to update\"; after the restart, Help shows the new version"),
        ("menubar", "The menu bar (File, Edit, View, Go, Tools, Help) has everything the old ••• menu had; Help → Keyboard shortcuts lists them all"),
    ]),
    ("Look and feel", &[
        ("theme", "The theme button (moon/sun) lists every theme; each one looks right, and it comes back after a restart"),
        ("flicker", "No flicker anywhere: scrolling, hovering videos, resizing the window"),
        ("dpi", "Text and icons are sharp at your display scaling"),
        ("feel", "Anything that feels slow, ugly, confusing or missing compared to Explorer? (note it)"),
    ]),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Verdict {
    #[default]
    Untested,
    Works,
    Broken,
    Meh,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ItemResult {
    pub verdict: Verdict,
    pub note: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum NoteKind {
    #[default]
    Bug,
    Request,
    Idea,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Note {
    pub kind: NoteKind,
    pub text: String,
    pub at: String,
    /// The folder trees was showing when the note was written.
    pub location: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Feedback {
    pub tester: String,
    pub results: std::collections::BTreeMap<String, ItemResult>,
    pub notes: Vec<Note>,
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Page {
    #[default]
    Checklist,
    Notes,
}

#[derive(Default)]
pub struct FeedbackUi {
    pub open: bool,
    pub data: Feedback,
    page: Page,
    draft: String,
    draft_kind: NoteKind,
    dirty_at: Option<f64>,
    pub status: Option<String>,
    loaded: bool,
}

fn file() -> PathBuf {
    crate::settings::config_dir().join("feedback.json")
}

impl FeedbackUi {
    pub fn load(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        if let Ok(s) = std::fs::read_to_string(file()) {
            if let Ok(d) = serde_json::from_str(&s) {
                self.data = d;
            }
        }
    }

    pub fn save(&self) {
        let p = file();
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Ok(s) = serde_json::to_string_pretty(&self.data) {
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    }

    pub fn tick(&mut self, now: f64) {
        if self.dirty_at.is_some_and(|t| now - t > 0.6) {
            self.dirty_at = None;
            self.save();
        }
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let total: usize = CHECKLIST.iter().map(|(_, items)| items.len()).sum();
        let done = self.data.results.values().filter(|r| r.verdict != Verdict::Untested).count();
        let broken = self.data.results.values().filter(|r| r.verdict == Verdict::Broken).count();
        (done, total, broken)
    }

    /// The whole thing as Markdown.
    pub fn report(&self, about: &str) -> String {
        let (done, total, broken) = self.counts();
        let mut s = String::from("# trees test notes\n\n");
        if !self.data.tester.trim().is_empty() {
            s.push_str(&format!("Tester: {}\n", self.data.tester.trim()));
        }
        s.push_str(&format!("{about}\nTested {done} of {total} items, {broken} broken.\n\n"));
        if !self.data.notes.is_empty() {
            s.push_str("## Notes\n\n");
            for n in &self.data.notes {
                let k = match n.kind {
                    NoteKind::Bug => "Bug",
                    NoteKind::Request => "Request",
                    NoteKind::Idea => "Idea",
                };
                s.push_str(&format!("- **{k}** ({}): {}", n.at, n.text.trim().replace('\n', "\n  ")));
                if !n.location.is_empty() {
                    s.push_str(&format!("\n  _in {}_", n.location));
                }
                s.push('\n');
            }
            s.push('\n');
        }
        s.push_str("## Checklist\n\n");
        for (area, items) in CHECKLIST {
            s.push_str(&format!("### {area}\n\n"));
            for (id, text) in *items {
                let r = self.data.results.get(*id).cloned().unwrap_or_default();
                let mark = match r.verdict {
                    Verdict::Untested => "⬜ not tried",
                    Verdict::Works => "✅ works",
                    Verdict::Broken => "❌ broken",
                    Verdict::Meh => "⚠️ works, but",
                };
                s.push_str(&format!("- {mark}: {text}"));
                if !r.note.trim().is_empty() {
                    s.push_str(&format!("\n  > {}", r.note.trim().replace('\n', "\n  > ")));
                }
                s.push('\n');
            }
            s.push('\n');
        }
        s
    }

    /// Save the report next to the user's other files and return where.
    pub fn export(&self, about: &str) -> std::io::Result<PathBuf> {
        let dir = dirs::desktop_dir().filter(|d| d.is_dir()).or_else(dirs::download_dir).or_else(dirs::home_dir).unwrap_or_else(std::env::temp_dir);
        let name = format!("trees-test-notes-{}.md", chrono::Local::now().format("%Y-%m-%d-%H%M"));
        let p = dir.join(name);
        std::fs::write(&p, self.report(about))?;
        Ok(p)
    }

    /// A GitHub "new issue" link with the report filled in (trimmed to fit a URL).
    pub fn issue_url(&self, about: &str) -> String {
        let (done, total, broken) = self.counts();
        let title = format!("Test notes: {done}/{total} tried, {broken} broken, {} notes", self.data.notes.len());
        let mut body = self.report(about);
        if body.len() > 6000 {
            let mut cut = 6000;
            while !body.is_char_boundary(cut) {
                cut -= 1;
            }
            body.truncate(cut);
            body.push_str("\n\n…(cut short to fit in a link: attach the exported .md file for the rest)");
        }
        format!("{ISSUES_URL}?title={}&body={}", urlencode(&title), urlencode(&body))
    }

    pub fn add_note(&mut self, kind: NoteKind, text: String, location: String, now: f64) {
        self.data.notes.push(Note { kind, text, at: chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(), location });
        self.dirty_at = Some(now);
    }

    /// The window. Returns links/files to open (handled by the app).
    pub fn show(&mut self, ctx: &egui::Context, th: &Theme, about: &str, location: &str, now: f64) -> Option<Out> {
        if !self.open {
            return None;
        }
        self.load();
        let mut out = None;
        let mut open = self.open;
        let (done, total, broken) = self.counts();
        // Open big and fully on screen: most of the window's height, centered.
        let screen = ctx.screen_rect();
        let size = vec2((screen.width() - 80.0).clamp(420.0, 820.0), (screen.height() - 90.0).clamp(320.0, 900.0));
        egui::Window::new("Test & feedback")
            .open(&mut open)
            .default_size(size)
            .default_pos(egui::pos2(screen.center().x - size.x / 2.0, screen.top() + 45.0))
            .max_size(screen.size() - vec2(24.0, 24.0))
            .min_size(vec2(420.0, 320.0))
            .constrain(true)
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let broken_txt = if broken > 0 { format!("  ·  {broken} broken") } else { String::new() };
                    for (p, label) in [(Page::Checklist, format!("Checklist  {done}/{total}{broken_txt}")), (Page::Notes, format!("Notes  {}", self.data.notes.len()))] {
                        let on = self.page == p;
                        let b = egui::Button::new(RichText::new(label).color(if on { Color32::WHITE } else { th.text })).fill(if on { th.accent } else { th.card }).corner_radius(14.0);
                        if ui.add(b).clicked() {
                            self.page = p;
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.data.tester).hint_text("Your name").desired_width(120.0)).changed().then(|| self.dirty_at = Some(now));
                    });
                });
                ui.add_space(4.0);
                // Quick note, always at hand.
                egui::Frame::new().fill(th.card).corner_radius(10).inner_margin(10).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        for (k, label) in [(NoteKind::Bug, "Bug"), (NoteKind::Request, "Request"), (NoteKind::Idea, "Idea")] {
                            ui.selectable_value(&mut self.draft_kind, k, label);
                        }
                    });
                    let hint = match self.draft_kind {
                        NoteKind::Bug => "What happened, and what did you expect?",
                        NoteKind::Request => "What should trees do?",
                        NoteKind::Idea => "Anything else",
                    };
                    ui.add(egui::TextEdit::multiline(&mut self.draft).hint_text(hint).desired_rows(2).desired_width(f32::INFINITY));
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!self.draft.trim().is_empty(), egui::Button::new("Add note")).clicked() {
                            let text = std::mem::take(&mut self.draft);
                            self.add_note(self.draft_kind, text, location.to_string(), now);
                            self.status = Some("Note saved".into());
                        }
                        ui.label(RichText::new("Saved on this PC as you go.").color(th.text_faint).small());
                    });
                });
                ui.add_space(6.0);
                let bottom_h = 84.0;
                egui::ScrollArea::vertical()
                    .id_salt(("feedback", self.page == Page::Checklist))
                    .max_height((ui.available_height() - bottom_h).max(120.0))
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.page {
                    Page::Checklist => {
                        for (area, items) in CHECKLIST {
                            ui.add_space(6.0);
                            ui.label(RichText::new(*area).strong().size(14.0).color(th.text));
                            for (id, text) in *items {
                                let r = self.data.results.entry(id.to_string()).or_default();
                                // One fixed-shape row: verdict buttons, the item
                                // (wrapping in its own column), a note box that's
                                // always there, so nothing moves when you use it.
                                let note_w = (ui.available_width() * 0.32).clamp(140.0, 260.0);
                                ui.horizontal_top(|ui| {
                                    for (v, label, col) in [(Verdict::Works, "✔", th.good), (Verdict::Meh, "~", th.warn), (Verdict::Broken, "✖", th.danger)] {
                                        let on = r.verdict == v;
                                        let b = egui::Button::new(RichText::new(label).color(if on { Color32::WHITE } else { col })).fill(if on { col } else { th.card }).min_size(vec2(26.0, 24.0));
                                        let tip = match v {
                                            Verdict::Works => "Works",
                                            Verdict::Meh => "Works, but…",
                                            _ => "Broken",
                                        };
                                        if ui.add(b).on_hover_text(tip).clicked() {
                                            r.verdict = if on { Verdict::Untested } else { v };
                                            self.dirty_at = Some(now);
                                        }
                                    }
                                    let text_w = (ui.available_width() - note_w - ui.spacing().item_spacing.x).max(80.0);
                                    ui.allocate_ui_with_layout(vec2(text_w, 24.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                                        ui.set_width(text_w);
                                        ui.add_space(4.0);
                                        ui.add(egui::Label::new(RichText::new(*text).color(if r.verdict == Verdict::Untested { th.text } else { th.text_weak })).wrap());
                                    });
                                    if ui.add(egui::TextEdit::singleline(&mut r.note).hint_text(RichText::new("note").color(th.text_faint)).desired_width(note_w)).changed() {
                                        self.dirty_at = Some(now);
                                    }
                                });
                                ui.add_space(2.0);
                            }
                        }
                    }
                    Page::Notes => {
                        if self.data.notes.is_empty() {
                            ui.label(RichText::new("No notes yet. Add one above, or press F1 anywhere in trees.").color(th.text_faint));
                        }
                        let mut remove = None;
                        for (i, n) in self.data.notes.iter_mut().enumerate().rev() {
                            egui::Frame::new().fill(th.card).corner_radius(8).inner_margin(8).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    let (k, col) = match n.kind {
                                        NoteKind::Bug => ("Bug", th.danger),
                                        NoteKind::Request => ("Request", th.accent),
                                        NoteKind::Idea => ("Idea", th.good),
                                    };
                                    ui.label(RichText::new(k).color(col).strong());
                                    ui.label(RichText::new(&n.at).color(th.text_faint).small());
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.small_button("Delete").clicked() {
                                            remove = Some(i);
                                        }
                                    });
                                });
                                if ui.add(egui::TextEdit::multiline(&mut n.text).desired_rows(1).desired_width(f32::INFINITY)).changed() {
                                    self.dirty_at = Some(now);
                                }
                                if !n.location.is_empty() {
                                    ui.label(RichText::new(format!("in {}", n.location)).color(th.text_faint).small());
                                }
                            });
                            ui.add_space(4.0);
                        }
                        if let Some(i) = remove {
                            self.data.notes.remove(i);
                            self.dirty_at = Some(now);
                        }
                    }
                });
                ui.separator();
                ui.label(RichText::new("When you're done, send it back:").color(th.text_weak).small());
                ui.horizontal_wrapped(|ui| {
                    if ui.add(egui::Button::new(RichText::new("Save report file").color(Color32::WHITE)).fill(th.accent)).on_hover_text("Writes a .md file to your Desktop and shows it, ready to send").clicked() {
                        self.save();
                        match self.export(about) {
                            Ok(p) => {
                                self.status = Some(format!("Saved {}", p.display()));
                                out = Some(Out::Reveal(p));
                            }
                            Err(e) => self.status = Some(format!("Couldn't save the report: {e}")),
                        }
                    }
                    if ui.button("Copy report").on_hover_text("Paste it into a text, email or chat").clicked() {
                        ctx.copy_text(self.report(about));
                        self.status = Some("Report copied".into());
                    }
                    if ui.button("Open as GitHub issue").on_hover_text("Needs a GitHub account with access to the trees repo").clicked() {
                        self.save();
                        out = Some(Out::Url(self.issue_url(about)));
                    }
                });
                // Always there (blank until something happens), so the window doesn't jump.
                ui.label(RichText::new(self.status.as_deref().unwrap_or(" ")).color(th.text_faint).small());
            });
        if !open {
            self.save();
        }
        self.open = open;
        out
    }
}

pub enum Out {
    Reveal(PathBuf),
    Url(String),
}

pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for (_, items) in CHECKLIST {
            for (id, _) in *items {
                assert!(seen.insert(*id), "duplicate checklist id {id}");
            }
        }
        assert!(seen.len() > 40);
    }

    #[test]
    fn report_has_results_and_notes() {
        let mut f = FeedbackUi::default();
        f.data.tester = "J".into();
        f.data.results.insert("hover".into(), ItemResult { verdict: Verdict::Broken, note: "stutters on 4K".into() });
        f.data.results.insert("menu".into(), ItemResult { verdict: Verdict::Works, note: String::new() });
        f.add_note(NoteKind::Request, "Add a gallery view".into(), "C:\\Videos".into(), 0.0);
        let r = f.report("trees 0.1.0");
        assert!(r.contains("Tester: J"));
        assert!(r.contains("❌ broken: Rest the mouse"));
        assert!(r.contains("> stutters on 4K"));
        assert!(r.contains("✅ works: Right-click shows"));
        assert!(r.contains("**Request**"));
        assert!(r.contains("_in C:\\Videos_"));
        assert!(r.contains("2 of"));
        assert_eq!(f.counts().2, 1);
    }

    #[test]
    fn issue_url_is_encoded_and_bounded() {
        let mut f = FeedbackUi::default();
        f.add_note(NoteKind::Bug, "x & y = z?\n".repeat(2000), String::new(), 0.0);
        let u = f.issue_url("about");
        assert!(u.starts_with(ISSUES_URL));
        assert!(!u.contains(' ') && !u.contains('\n'));
        assert!(u.len() < 20_000);
        assert_eq!(urlencode("a b&c/é"), "a%20b%26c%2F%C3%A9");
    }
}
