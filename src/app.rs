//! The window: tabs, toolbar, sidebar, the files (or space) view, the
//! preview pane, the status bar, dialogs, keyboard shortcuts, and every
//! action those can trigger.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use eframe::egui::{self, vec2, Align, Color32, CornerRadius, Key, Layout, RichText, Sense, Stroke};

use crate::entries::{self, human_size, Entry};
use crate::fileops::{self, Conflict, OpKind, Progress, Undo};
use crate::icons::{self, Icon};
use crate::preview::{MediaInfo, Player};
use crate::settings::{Settings, ViewMode};
use crate::shell::{self, Drive, MenuOutcome};
use crate::space::view::SpaceState;
use crate::tab::{Location, Tab, TabView};
use crate::theme::Theme;
use crate::thumbs::Thumbs;

pub mod agent;
mod folders;
pub use folders::shows_face;
mod menubar;
mod menuprefs;
mod searchbox;
mod sharing;
mod pictures;
mod shelves;
mod tags;
pub mod treemap;
pub use tags::LabelQuery;

/// Frames painted between asking for a native menu and opening it. The
/// right-click frame changes the selection after the side panel and status
/// bar were drawn, so one more full frame has to reach the screen first or
/// the menu sits over the old selection.
pub const MENU_WAIT_FRAMES: u8 = 1;

/// The shell's own (modal) menus; these wait for [`menu_step`]. trees' own
/// menu (ContextMenu, BackgroundMenu) is drawn by egui and needs no wait.
pub fn is_native_menu(a: &Action) -> bool {
    matches!(a, Action::NativeMenu { .. } | Action::BackgroundNative { .. })
}

/// What a right-click on items opens: the Windows menu when that's the
/// user's choice or Alt was held (its extended verbs), else trees' own.
pub fn right_click_opens_native(native_first: bool, extended: bool) -> bool {
    native_first || extended
}

/// One frame's step for a waiting native menu: what to open now, and what
/// keeps waiting.
pub fn menu_step<T>(pending: Option<(T, u8)>) -> (Option<T>, Option<(T, u8)>) {
    match pending {
        Some((a, 0)) => (Some(a), None),
        Some((a, n)) => (None, Some((a, n - 1))),
        None => (None, None),
    }
}

/// trees' own right-click menu while it's up.
#[derive(Clone)]
pub struct TreesMenu {
    /// What it's for; empty: the folder's empty space.
    pub paths: Arc<Vec<PathBuf>>,
    pub pos: egui::Pos2,
    /// The first item is a folder: worked out once, when the menu opens.
    pub first_dir: bool,
}

pub enum Action {
    Open(PathBuf),
    OpenNewTab(PathBuf),
    Navigate(Location),
    /// A right-click on the selection (trees' menu, or the Windows one).
    ContextMenu { extended: bool },
    /// A right-click on a folder's empty space.
    BackgroundMenu { extended: bool },
    /// The Windows menu for the selection; `ours` puts trees' items on top.
    NativeMenu { extended: bool, ours: bool },
    /// The Windows menu for the folder's empty space.
    BackgroundNative { extended: bool },
    /// A Windows menu command pinned to trees' menu.
    ShellVerb { paths: Vec<PathBuf>, verb: String },
    /// Files dragged past the window's edge: Windows' drag and drop takes over.
    DragOut(Vec<PathBuf>),
    Info(PathBuf),
    DropOn { target: PathBuf, paths: Vec<PathBuf>, copy: bool },
    Rename(PathBuf),
    CommitRename,
    Recycle(Vec<PathBuf>),
    DeleteForever(Vec<PathBuf>),
    Copy,
    Cut,
    Paste,
    Undo,
    /// A toast's button.
    UndoToast(ToastButton),
    NewFolder,
    NewTextFile,
    Properties(Vec<PathBuf>),
    OpenWith(PathBuf),
    CopyPath(Vec<PathBuf>),
    Terminal(PathBuf),
    Reveal(PathBuf),
    Pin(PathBuf),
    Unpin(PathBuf),
    OpenInScrub(PathBuf),
    Analyze(PathBuf),
    SelectAll,
    /// Open a tab with every file of a kind on the PC (all videos...).
    Library(entries::Kind),
    /// Open a Claude session about these files.
    AskClaude(Vec<PathBuf>),
    /// Open a tab listing these files (all copies of a duplicate...).
    ShowFiles { title: String, paths: Vec<PathBuf> },
    /// Nothing moves on disk. None: a new shelf.
    PutOnShelf { shelf: Option<u64>, paths: Vec<PathBuf> },
    TakeOffShelf { shelf: u64, paths: Vec<PathBuf> },
    /// A sidebar tag, person or Favourites: list their files.
    ShowLabel(LabelQuery),
    /// Open the tag picker for these (at `pos`, else the mouse).
    TagPicker { paths: Vec<PathBuf>, pos: Option<egui::Pos2> },
    TagFiles { paths: Vec<PathBuf>, tag: i64 },
    Untag { paths: Vec<PathBuf>, tag: i64 },
    Toast(String),
    /// The tree map of a folder.
    TreeMap(PathBuf),
    /// Every file below a folder, in one flat list (a new tab).
    Subtree(PathBuf),
    /// Estimate how much these would shrink compressed (a small window).
    Compress(Vec<PathBuf>),
    /// Copy a home-network share link for one file (share/).
    ShareLink(PathBuf),
    /// Offer one file to another trees on the home network (a device id).
    SendTo { path: PathBuf, device: String },
}

pub enum Confirm {
    DeleteForever(Vec<PathBuf>),
    EmptyBin,
    /// Recycle from the tree map: (paths, bytes).
    Recycle(Vec<PathBuf>, u64),
}

pub struct InfoCard {
    pub entry: Entry,
    pub pos: egui::Pos2,
}

pub struct Toast {
    pub text: String,
    pub until: f64,
    pub button: Option<ToastButton>,
}

/// What a toast's button does.
#[derive(Clone)]
pub enum ToastButton {
    /// Undo the change the toast is about, whatever came after it.
    Undo(u64),
    /// An undo that didn't work.
    TryAgain(Undo),
}

/// Changes that can be undone, the latest last. Each has a number, so a
/// toast undoes its own.
#[derive(Default)]
pub struct Undos {
    list: Vec<(u64, Undo)>,
    count: u64,
    /// The number of the one taken last.
    pub taken: u64,
}

impl Undos {
    pub fn push(&mut self, u: Undo) -> u64 {
        self.count += 1;
        self.list.push((self.count, u));
        self.count
    }

    pub fn last(&self) -> Option<&(u64, Undo)> {
        self.list.last()
    }

    pub fn has(&self, id: u64) -> bool {
        self.list.iter().any(|u| u.0 == id)
    }

    /// Whether a later change was to the same items as this one.
    pub fn covered(&self, id: u64) -> bool {
        let Some(i) = self.list.iter().position(|u| u.0 == id) else { return false };
        self.list[i + 1..].iter().any(|later| self.list[i].1.meets(&later.1))
    }

    /// Takes the change with this number, or the latest.
    pub fn take(&mut self, id: Option<u64>) -> Option<Undo> {
        let i = match id {
            Some(id) => self.list.iter().position(|u| u.0 == id)?,
            None => self.list.len().checked_sub(1)?,
        };
        let (id, u) = self.list.remove(i);
        self.taken = id;
        Some(u)
    }
}

pub struct App {
    pub settings: Settings,
    pub theme: Theme,
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub thumbs: Thumbs,
    pub hover: Option<Player>,
    pub pane_player: Option<Player>,
    pub mpv_error: Option<String>,
    /// The video the mouse is resting on this frame, and since when.
    pub hover_wanted: Option<PathBuf>,
    pub hover_target: Option<PathBuf>,
    pub hover_since: f64,
    /// Is the video under the mouse / in the pane online only? (cloud.rs)
    hover_cloud: crate::cloud::CloudCheck,
    pub pane_cloud: crate::cloud::CloudCheck,
    pub hover_px: (i32, i32),
    pub hover_tex: Option<egui::TextureId>,
    pub pane_px: (i32, i32),
    pub pane_tex: Option<egui::TextureId>,
    pub actions: Vec<Action>,
    /// A native context menu waiting to open, and how many more frames to
    /// paint first (see [`menu_step`]).
    pub menu_pending: Option<(Action, u8)>,
    /// Closing the window while files are being copied.
    quit: Quit,
    pub clip: Option<(Vec<PathBuf>, bool)>,
    pub jobs: Vec<Arc<Progress>>,
    pub undo: Undos,
    pub toasts: Vec<Toast>,
    pub confirm: Option<Confirm>,
    pub info: Option<InfoCard>,
    pub media: HashMap<PathBuf, Option<MediaInfo>>,
    probe_tx: Sender<(PathBuf, Option<MediaInfo>)>,
    probe_rx: Receiver<(PathBuf, Option<MediaInfo>)>,
    pub folder_sizes: HashMap<PathBuf, Option<u64>>,
    size_tx: Sender<(PathBuf, u64)>,
    size_rx: Receiver<(PathBuf, u64)>,
    pub drives: Vec<Drive>,
    drives_at: f64,
    pub hwnd: isize,
    pub space: SpaceState,
    pub address_edit: Option<String>,
    pub focus_search: bool,
    /// Updater bookkeeping: when to look again, whether a check ran this run,
    /// and the last phase shown (so manual results toast once).
    pub update_next: f64,
    pub update_seen: crate::update::Phase,
    /// A group being renamed: (index, text).
    pub group_edit: Option<(usize, String)>,
    /// The shelf being named: (id, text).
    shelf_edit: Option<(u64, String)>,
    /// Being put on shelves: which are folders and which files is asked on a thread.
    shelf_puts: Vec<(u64, Receiver<shelves::Put>)>,
    /// Undos under way, and their numbers in the list (shelves follow).
    undo_moves: Vec<(Arc<Progress>, u64)>,
    follows: shelves::Follows,
    /// The picture being looked at; it has the whole window.
    picture: Option<pictures::PictureUi>,
    /// When to start the search typed so far (search-as-you-type, debounced).
    pub search_due: Option<f64>,
    /// The selected picture: None until it's read, Some(None) if it couldn't be.
    pub image_preview: Option<(PathBuf, Option<Option<egui::TextureHandle>>)>,
    /// None: still being read.
    pub text_preview: Option<(PathBuf, Option<String>)>,
    pub text_tx: Sender<(PathBuf, String)>,
    pub text_rx: Receiver<(PathBuf, String)>,
    /// Boxed so its address is stable for mpv's repaint callbacks.
    pub repaint: Box<egui::Context>,
    settings_dirty: Option<f64>,
    pub scrub: Option<PathBuf>,
    pub now: f64,
    pub grid_cols: usize,
    pub fallback: Option<TreesMenu>,
    /// Tags, favourites and people shared with scrub (app/tags.rs).
    pub labels: tags::LabelsUi,
    /// Agent access and the panel layout (app/agent.rs).
    pub agent: agent::AgentUi,
    /// Folder-exists answers for the sidebar, checked off the UI thread (dircache.rs).
    pub dirs: crate::dircache::DirCache,
    /// A drive list being read on a worker (volume info can stall on a sleeping disk).
    drives_rx: Option<Receiver<(Vec<shell::Drive>, Vec<PathBuf>)>>,
    /// As `shell::letters` last said.
    letters: Vec<PathBuf>,
    /// When the crash.log state line was last refreshed.
    crash_state_at: f64,
    pub scroll: (f32, f32),
    pub feedback: crate::feedback::FeedbackUi,
    pub help: menubar::HelpWindows,
    pub img_tx: Sender<(PathBuf, Option<egui::ColorImage>)>,
    pub img_rx: Receiver<(PathBuf, Option<egui::ColorImage>)>,
    /// Folder summaries for faces, peeks, columns and insights (folderinfo.rs).
    pub folders: crate::folderinfo::FolderInfo,
    pub fui: folders::FolderUi,
    /// The details header: sideways scroll, a header being dragged.
    pub cols: crate::columns::ColUi,
    /// The search box (app/searchbox.rs).
    pub sui: searchbox::SearchUi,
    /// The tree map (app/treemap.rs).
    pub tm: treemap::TreeMapUi,
    /// Compression estimates this session, by what was estimated.
    pub estimates: HashMap<Vec<PathBuf>, Arc<crate::compress::Job>>,
    /// The estimate shown in the small window (right-click → Compression estimate).
    pub est_window: Option<Vec<PathBuf>>,
    /// Home-network sharing windows and prompts (app/sharing.rs).
    pub share: sharing::ShareUi,
    /// How many of the first tabs are pinned (tabstrip.rs).
    pub tab_pins: usize,
    /// A drag out to another app just ended: egui still thinks the button is
    /// down (Windows' drag loop ate the release), so the next frame's input
    /// gets one. And what went out, so dropping it back on trees isn't a copy.
    pub drag_release: bool,
    pub dragged_out: Option<(Vec<PathBuf>, std::time::Instant)>,
    /// The "Right-click menu" settings window.
    pub menu_prefs_open: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, start: Option<PathBuf>) -> App {
        // From here on, telling a .ts video from TypeScript never reads the disk on this thread.
        crate::tsniff::mark_ui_thread();
        let mut settings = Settings::load();
        crate::shelf::number(&mut settings.shelves);
        let mut theme = Theme::named(&settings.theme, settings.dark);
        crate::theme::install_fonts(&cc.egui_ctx);
        // An Easter egg theme worn last time (TREES_OPEN_VIEW=egg:<id> for captures).
        let egg = std::env::var("TREES_OPEN_VIEW").ok().and_then(|v| v.strip_prefix("egg:").and_then(crate::eggs::Egg::from_id)).or_else(|| crate::eggs::Egg::from_id(&settings.egg));
        crate::eggs::set_active(egg);
        match egg {
            Some(e) => {
                theme = e.theme();
                e.apply(&cc.egui_ctx);
            }
            None => theme.apply(&cc.egui_ctx),
        }
        egui_extras_install(&cc.egui_ctx);
        let repaint = Box::new(cc.egui_ctx.clone());
        let rp = &*repaint as *const egui::Context as *mut std::ffi::c_void;

        // The hover player is made now, while eframe lends its GL loader;
        // that also records every GL function for the pane's player later.
        let (mut hover, mut mpv_error) = (None, None);
        if let Some(gpa) = cc.get_proc_address {
            let borrowed: crate::gl_procs::BorrowedGetProc = gpa;
            let ctx_ptr = &borrowed as *const _ as *mut std::ffi::c_void;
            match unsafe { Player::new(crate::gl_procs::recording_cb, ctx_ptr, rp, true) } {
                Ok(p) => hover = Some(p),
                Err(e) => mpv_error = Some(format!("{e:#}")),
            }
        } else {
            mpv_error = Some("trees needs the OpenGL renderer for video previews".into());
        }
        let pane_player = if hover.is_some() {
            unsafe { Player::new(crate::gl_procs::cached_cb, std::ptr::null_mut(), rp, false) }.ok()
        } else {
            None
        };

        let mut tabs: Vec<Tab> = Vec::new();
        let mut tab_pins = 0;
        if let Some(p) = start {
            // A one-off launch: don't let closing it replace the saved tabs.
            settings.keep_saved_tabs = true;
            // A file: open its folder with the file selected.
            if crate::dircache::folder_soon(&p) {
                tabs.push(Tab::new(Location::Folder(p)));
            } else if let Some(dir) = p.parent() {
                let mut t = Tab::new(Location::Folder(dir.to_path_buf()));
                t.select_after_load = vec![p.clone()];
                tabs.push(t);
            }
        } else {
            let (shelves, folders): (Vec<PathBuf>, Vec<PathBuf>) = settings.tabs.iter().cloned().partition(|p| Location::saved_shelf(p, &settings.shelves).is_some());
            let there = crate::dircache::still_folders(&folders, crate::dircache::WAIT, crate::dircache::surely_gone);
            let gone: HashSet<&PathBuf> = folders.iter().zip(there).filter(|(_, there)| !there).map(|(p, _)| p).collect();
            let saved: Vec<PathBuf> = settings.tabs.iter().filter(|p| shelves.contains(p) || !gone.contains(p)).cloned().collect();
            // Pinned tabs first, as they were.
            let (order, pins) = crate::tabstrip::pinned_first(&saved, &settings.pinned_tabs);
            tab_pins = pins;
            for i in order {
                tabs.push(Tab::new(Location::saved_shelf(&saved[i], &settings.shelves).unwrap_or_else(|| Location::Folder(saved[i].clone()))));
            }
        }
        if tabs.is_empty() {
            tabs.push(Tab::new(dirs::home_dir().map(Location::Folder).unwrap_or(Location::Computer)));
        }
        for t in &mut tabs {
            t.sort_hint = settings.sort;
            t.reload(&cc.egui_ctx);
        }
        let cfg = crate::settings::config_dir();
        std::thread::spawn(move || crate::space::history::sample_drives(&cfg));
        // Explorer's "Open in sift", left over from before the rename.
        std::thread::spawn(|| {
            let n = shell::remove_stale_sift_verbs();
            if n > 0 {
                eprintln!("trees: removed {n} stale \"Open in sift\" Explorer entries");
            }
        });
        let (probe_tx, probe_rx) = channel();
        let (size_tx, size_rx) = channel();
        let (img_tx, img_rx) = channel();
        let (text_tx, text_rx) = channel();
        let agent = agent::AgentUi::new(&cc.egui_ctx, &settings);
        let mut app = App {
            agent,
            thumbs: Thumbs::new(&cc.egui_ctx),
            theme,
            settings,
            tabs,
            active: 0,
            hover,
            pane_player,
            mpv_error,
            hover_wanted: None,
            hover_target: None,
            hover_since: 0.0,
            hover_cloud: Default::default(),
            pane_cloud: Default::default(),
            hover_px: (448, 252),
            hover_tex: None,
            pane_px: (640, 360),
            pane_tex: None,
            actions: Vec::new(),
            menu_pending: None,
            quit: Quit::No,
            clip: None,
            jobs: Vec::new(),
            undo: Undos::default(),
            toasts: Vec::new(),
            confirm: None,
            info: None,
            media: HashMap::new(),
            probe_tx,
            probe_rx,
            folder_sizes: HashMap::new(),
            size_tx,
            size_rx,
            drives: Vec::new(),
            drives_at: 0.0,
            hwnd: 0,
            space: SpaceState::default(),
            address_edit: None,
            focus_search: false,
            update_next: 5.0,
            update_seen: crate::update::Phase::Idle,
            group_edit: None,
            shelf_edit: None,
            shelf_puts: Vec::new(),
            undo_moves: Vec::new(),
            follows: Default::default(),
            picture: None,
            search_due: None,
            image_preview: None,
            text_preview: None,
            text_tx,
            text_rx,
            repaint,
            settings_dirty: None,
            scrub: shell::scrub_exe(),
            now: 0.0,
            grid_cols: 1,
            fallback: None,
            labels: Default::default(),
            dirs: {
                let c = cc.egui_ctx.clone();
                crate::dircache::DirCache::new(move || c.request_repaint())
            },
            drives_rx: None,
            letters: Vec::new(),
            crash_state_at: -1.0,
            scroll: (0.0, 0.0),
            feedback: { let mut f = crate::feedback::FeedbackUi::default(); f.open = std::env::var_os("TREES_OPEN_FEEDBACK").is_some(); f },
            help: Default::default(),
            img_tx,
            img_rx,
            folders: {
                let c = cc.egui_ctx.clone();
                crate::folderinfo::FolderInfo::new(Arc::new(move || c.request_repaint()))
            },
            fui: Default::default(),
            cols: Default::default(),
            sui: Default::default(),
            tm: Default::default(),
            estimates: HashMap::new(),
            est_window: None,
            share: Default::default(),
            tab_pins,
            drag_release: false,
            dragged_out: None,
            menu_prefs_open: false,
        };
        let c = cc.egui_ctx.clone();
        crate::saver::when_failed(move || c.request_repaint());
        // Listing drives can wait on a sleeping disk or a network drive, so the
        // window opens first; `poll` takes the list.
        app.refresh_drives();
        // For captures and screenshots: open a view of the start folder
        // (TREES_OPEN_VIEW=treemap, treemap-list, subtree, compress, shared-links, phone, agents, crop:<picture>, color:<picture>, draw:<picture> or search:<text>).
        if let (Some(v), Some(dir)) = (std::env::var("TREES_OPEN_VIEW").ok(), app.current_dir()) {
            match v.as_str() {
                "treemap" => app.actions.push(Action::TreeMap(dir)),
                // The same with the root's "+K more" open as a list.
                "treemap-list" => {
                    app.tm.root = Some(dir.clone());
                    app.tm.need_fit = true;
                    app.tm.listed.insert(Vec::new());
                    app.actions.push(Action::TreeMap(dir));
                }
                "subtree" => app.actions.push(Action::Subtree(dir)),
                "compress" => app.actions.push(Action::Compress(vec![dir])),
                "shared-links" => app.share.links_open = true,
                "phone" => app.share.phone_open = true,
                "agents" => app.agent.open = true,
                _ => {
                    if let Some(p) = v.strip_prefix("crop:") {
                        app.open_picture(p.into(), &cc.egui_ctx);
                        app.crop_picture();
                    }
                    if let Some(p) = v.strip_prefix("color:") {
                        app.open_picture(p.into(), &cc.egui_ctx);
                        app.color_picture();
                    }
                    if let Some(p) = v.strip_prefix("draw:") {
                        app.open_picture(p.into(), &cc.egui_ctx);
                        app.draw_picture();
                    }
                    if let Some(q) = v.strip_prefix("search:") {
                        app.tab().filter = q.to_string();
                        app.search_due = Some(0.0);
                        app.focus_search = true;
                    }
                }
            }
        }
        // What the last update did (the helper leaves a note).
        if let Some(o) = crate::update::take_outcome() {
            app.toast(if o.ok { format!("Updated to trees {}", o.version) } else { format!("The update to {} didn't install. {}", o.version, o.message) });
        }
        // settings.json had values this build couldn't read: say so once
        // (longer than a normal toast: it names the backup copy).
        if let Some(p) = crate::settings::LOAD_PROBLEM.lock().ok().and_then(|mut g| g.take()) {
            app.toasts.push(Toast { text: p, until: 12.0, button: None });
        }
        app
    }

    pub fn tab(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    pub fn tab_ref(&self) -> &Tab {
        &self.tabs[self.active]
    }

    pub fn save_soon(&mut self) {
        self.settings_dirty = Some(self.now);
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        // Long messages stay up long enough to read.
        let text = text.into();
        let secs = (text.chars().count() as f64 * 0.06).clamp(4.0, 15.0);
        self.toasts.push(Toast { text, until: self.now + secs, button: None });
    }

    fn toast_undo(&mut self, text: impl Into<String>, id: u64) {
        self.toasts.push(Toast { text: text.into(), until: self.now + 6.0, button: Some(ToastButton::Undo(id)) });
    }

    /// Every copy, move and delete starts here.
    fn start_job(&mut self, kind: OpKind, paths: Vec<PathBuf>, to: Option<PathBuf>) -> Arc<Progress> {
        if kind != OpKind::Copy {
            self.let_go_below(&paths);
        }
        let j = fileops::start(kind, paths, to);
        self.jobs.push(j.clone());
        j
    }

    /// Undo on a worker: a big folder or a slow drive mustn't freeze the window.
    /// `id`: its number in the list; none for another try.
    fn start_undo(&mut self, u: Undo, id: Option<u64>) -> Arc<Progress> {
        let running = self.jobs.iter().filter(|j| j.kind == OpKind::Undo).cloned().collect();
        self.let_go_below(&u.paths().into_iter().map(Path::to_path_buf).collect::<Vec<_>>());
        let j = fileops::start_undo(u, running);
        self.undo_moves.push((j.clone(), id.unwrap_or(0)));
        self.jobs.push(j.clone());
        // No button for a change that's being undone already.
        let undo = &self.undo;
        self.toasts.retain(|t| !matches!(t.button, Some(ToastButton::Undo(id)) if !undo.has(id)));
        j
    }

    /// Media details for the pane and info card, probed once per file.
    pub fn media_info(&mut self, path: &Path) -> Option<&MediaInfo> {
        if !self.media.contains_key(path) {
            self.media.insert(path.to_path_buf(), None);
            if self.hover.is_some() {
                let tx = self.probe_tx.clone();
                let p = path.to_path_buf();
                let ctx = (*self.repaint).clone();
                std::thread::spawn(move || {
                    // Reading an online-only file would download it.
                    let info = if crate::cloud::online_only(&p) { None } else { crate::preview::probe(&p) };
                    let _ = tx.send((p, info));
                    ctx.request_repaint();
                });
            }
        }
        self.media.get(path).and_then(|m| m.as_ref())
    }

    /// A folder's total size, worked out once in the background.
    pub fn folder_size(&mut self, path: &Path) -> Option<u64> {
        if !self.folder_sizes.contains_key(path) {
            self.folder_sizes.insert(path.to_path_buf(), None);
            let tx = self.size_tx.clone();
            let p = path.to_path_buf();
            let ctx = (*self.repaint).clone();
            std::thread::spawn(move || {
                let n = fileops::tree_size(&p);
                let _ = tx.send((p, n));
                ctx.request_repaint();
            });
        }
        self.folder_sizes.get(path).copied().flatten()
    }

    /// One line for crash.log: what's on screen (no file names beyond the tab's).
    fn crash_state(&self) -> String {
        let t = self.tab_ref();
        let search = t.search.as_ref().map(|s| {
            let o = std::sync::atomic::Ordering::Relaxed;
            format!(", search '{}' ({}, {} looked at{})", s.query, if s.done.load(o) { "done" } else { "running" }, s.scanned.load(o), if s.capped.load(o) { ", capped" } else { "" })
        });
        format!(
            "tab {}/{} '{}', view {:?}, {} items ({} shown, {} selected){}{}{}",
            self.active + 1,
            self.tabs.len(),
            t.title(),
            t.view,
            t.entries.len(),
            t.visible.len(),
            t.selected.len(),
            search.unwrap_or_default(),
            if self.fallback.is_some() { ", trees menu open" } else { "" },
            if self.labels.picker.is_some() { ", tag picker open" } else { "" },
        )
    }

    /// Asks the disk only when nothing here tells, and doesn't wait for it long.
    /// A tab reads its folder on a thread, and shows what went wrong.
    fn is_folder(&self, p: &Path) -> bool {
        self.known_folder(p).unwrap_or_else(|| crate::dircache::folder_soon(p))
    }

    fn known_folder(&self, p: &Path) -> Option<bool> {
        known_folder(p, self.settings.pinned.iter().chain(&self.settings.recent), &self.tab_ref().entries)
    }

    /// Those of `paths` that are folders. Asks about all the others at once.
    fn only_folders(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        only_folders(paths, |p| self.known_folder(p), |ask| crate::dircache::ask_all(ask, crate::dircache::WAIT, crate::dircache::look))
    }

    /// Open trees' own menu for `paths` at the mouse.
    fn open_trees_menu(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        let first_dir = paths.first().is_some_and(|p| self.is_folder(p));
        self.fallback = Some(TreesMenu { paths: Arc::new(paths), pos: ctx.pointer_latest_pos().unwrap_or_default(), first_dir });
    }

    /// Re-read the drive list on a worker; `poll` takes the answer.
    fn refresh_drives(&mut self) {
        if self.drives_rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = (*self.repaint).clone();
        std::thread::spawn(move || {
            let _ = tx.send((shell::drives(), shell::letters()));
            ctx.request_repaint();
        });
        self.drives_rx = Some(rx);
    }

    /// A tag / person / favourites tab, once the labels worker found its files.
    fn show_label_files(&mut self, title: String, paths: Vec<PathBuf>, ctx: &egui::Context) {
        if paths.is_empty() {
            self.toast(format!("{title}: none of its files are on this PC right now."));
            return;
        }
        // Already open in a tab: replace it with the fresh list.
        if let Some(i) = self.tabs.iter().position(|t| t.search.as_ref().is_some_and(|s| s.query == title)) {
            self.tabs.remove(i);
            (self.active, self.tab_pins) = crate::tabstrip::after_close(self.active, self.tab_pins, i, self.tabs.len());
        }
        self.apply(Action::ShowFiles { title, paths }, ctx);
    }

    /// Where pasted, dropped and new files go: the folder, or a shelf's save folder.
    pub(crate) fn target_dir(&self) -> Option<PathBuf> {
        let t = self.tab_ref();
        // A shelf narrowed to one of its folders: that one.
        t.lib_folder.as_deref().filter(|d| t.loc.shelf().is_some_and(|s| s.holds(d))).or(t.loc.target()).map(Path::to_path_buf)
    }

    fn current_dir(&self) -> Option<PathBuf> {
        self.tab_ref().loc.folder().map(Path::to_path_buf)
    }

    fn poll(&mut self, ctx: &egui::Context) {
        self.thumbs.poll(ctx);
        self.labels.poll(ctx);
        for ev in std::mem::take(&mut self.labels.events) {
            match ev {
                tags::LabelEvent::Files { title, paths } => self.show_label_files(title, paths, ctx),
                tags::LabelEvent::Error(e) => self.toast(e),
                tags::LabelEvent::Changed => self.labels_changed(),
            }
        }
        self.poll_shelf_puts(ctx);
        while let Some(e) = crate::saver::failed() {
            self.toast(e);
        }
        self.poll_update(ctx);
        let (sort, hidden, now) = (self.settings.sort, self.settings.show_hidden, self.now);
        self.mind_watchers(ctx);
        for t in &mut self.tabs {
            t.poll(ctx, sort, hidden, now);
        }
        while let Ok((p, info)) = self.probe_rx.try_recv() {
            if let Some(d) = info.as_ref().and_then(|i| i.duration) {
                self.thumbs.set_duration(&p, d);
            }
            self.media.insert(p, info);
        }
        while let Ok((p, n)) = self.size_rx.try_recv() {
            self.folder_sizes.insert(p, Some(n));
        }
        let space = &self.space;
        self.folders.poll(|p| folders::scan_facts(space, p));
        // Finished file operations: undo entry, select results, report errors.
        let mut finished = Vec::new();
        self.jobs.retain(|j| {
            if j.finished.load(std::sync::atomic::Ordering::Acquire) {
                finished.push(j.clone());
                false
            } else {
                true
            }
        });
        for j in finished {
            let errors = j.errors.lock().unwrap().clone();
            let done: Vec<PathBuf> = j.done.lock().unwrap().iter().map(|(_, t)| t.clone()).filter(|t| !t.as_os_str().is_empty()).collect();
            self.count_cleared(&j, ctx);
            let mut undo_id = 0;
            if let Some(u) = Undo::for_job(&j) {
                let n = j.done.lock().unwrap().len();
                let msg = match j.kind {
                    OpKind::Copy => format!("Copied {n} item{}", if n == 1 { "" } else { "s" }),
                    OpKind::Move => format!("Moved {n} item{}", if n == 1 { "" } else { "s" }),
                    OpKind::Recycle => format!("Moved {n} item{} to the Recycle Bin", if n == 1 { "" } else { "s" }),
                    OpKind::Delete | OpKind::Undo => String::new(),
                };
                let id = self.undo.push(u);
                undo_id = id;
                self.toast_undo(msg, id);
            } else if j.replaced_for_good.load(std::sync::atomic::Ordering::Relaxed) > 0 {
                // Everything was replaced for good: done, but nothing to undo.
                self.toast(if j.kind == OpKind::Move { "Moved; the old items were replaced permanently" } else { "Copied; the old items were replaced permanently" });
            }
            if j.kind == OpKind::Move {
                let merged: std::collections::HashSet<PathBuf> = j.merged.lock().unwrap().iter().cloned().collect();
                let went = j.done.lock().unwrap().iter().filter(|(_, t)| !t.as_os_str().is_empty()).cloned().collect::<Vec<_>>();
                let moves = went.into_iter().map(|(from, to)| crate::shelf::Moved { merged: merged.contains(&from), from, to }).collect();
                self.shelves_follow(shelves::Follow { moves, undo: undo_id, back: false });
            }
            if let Some(i) = self.undo_moves.iter().position(|(u, _)| Arc::ptr_eq(u, &j)) {
                let (_, undo) = self.undo_moves.swap_remove(i);
                let moves: Vec<_> = j.back.lock().unwrap().iter().map(|(from, to)| crate::shelf::Moved { from: from.clone(), to: to.clone(), merged: false }).collect();
                if !moves.is_empty() {
                    self.shelves_follow(shelves::Follow { moves, undo, back: true });
                }
            }
            if matches!(j.kind, OpKind::Copy | OpKind::Move) && !done.is_empty() {
                let dir = done[0].parent().map(Path::to_path_buf);
                let t = self.tab();
                if dir.as_deref().is_some_and(|d| t.loc.shows(d)) {
                    t.select_after_load = done.clone();
                    t.reload(ctx);
                }
            }
            if j.kind == OpKind::Move && self.clip.as_ref().is_some_and(|c| c.1) {
                self.clip = None;
            }
            if j.kind == OpKind::Undo {
                let what = j.current.lock().unwrap().clone();
                match errors.first() {
                    Some(e) => {
                        let again = j.again.lock().unwrap().take();
                        self.toast(format!("Couldn't undo: {e}"));
                        if let (Some(u), Some(t)) = (again, self.toasts.last_mut()) {
                            t.button = Some(ToastButton::TryAgain(u));
                            t.until += 6.0;
                        }
                    }
                    None if j.cancel.load(std::sync::atomic::Ordering::Relaxed) && j.done.lock().unwrap().is_empty() => {}
                    None => self.toast(format!("{what}: done")),
                }
            } else if let Some(e) = errors.first() {
                let more = if errors.len() > 1 { format!(" (and {} more)", errors.len() - 1) } else { String::new() };
                self.toast(format!("{e}{more}"));
            }
            for t in &mut self.tabs {
                t.dirty_since.get_or_insert(now);
            }
            self.space.mark_stale();
        }
        if self.now - self.drives_at > 5.0 && self.drives_rx.is_none() {
            self.drives_at = self.now;
            self.refresh_drives();
        }
        if let Some(rx) = &self.drives_rx {
            match rx.try_recv() {
                Ok((d, letters)) => {
                    if d.iter().map(|d| &d.mount).ne(self.drives.iter().map(|d| &d.mount)) {
                        self.dirs.invalidate();
                    }
                    // A letter can be there a while before its drive is.
                    let came = d.iter().map(|d| &d.mount).filter(|m| !self.drives.iter().any(|d| d.mount == **m));
                    let new: Vec<PathBuf> = came.chain(letters.iter().filter(|l| !self.letters.contains(l))).cloned().collect();
                    for t in self.tabs.iter_mut().filter(|t| t.waits_for(&new)) {
                        t.reload(ctx);
                    }
                    self.drives = d;
                    self.letters = letters;
                    self.drives_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.drives_rx = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        self.poll_follows(ctx);
        self.space.poll(ctx);
        if let Some(r) = self.space.bin_answer() {
            match r {
                Ok(()) => {
                    self.toast("Recycle Bin emptied");
                    self.space.bin_emptied();
                    self.drives_at = 0.0; // the free space changed
                }
                Err(e) => self.toast(e),
            }
        }
        if let Some(Ok((title, files))) = self.space.small.as_ref().map(|rx| rx.try_recv()) {
            self.space.small = None;
            if files.is_empty() {
                self.toast("Those files aren't there any more. Scan again to update the map.");
            } else {
                let mut t = Tab::new(Location::Computer).sorted_by(self.settings.sort);
                t.show_list(title, files);
                t.refilter(self.settings.show_hidden);
                if t.visible.is_empty() {
                    self.toast("They're all hidden files. Turn on Show hidden items (the eye) to list them.");
                } else {
                    self.tabs.push(t);
                    self.active = self.tabs.len() - 1;
                }
            }
        }
        self.toasts.retain(|t| t.until > now);
        if !self.toasts.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        if self.settings_dirty.is_some_and(|t| now - t > 0.8) {
            self.settings_dirty = None;
            self.settings.save();
        }
    }

    /// The space screens follow a finished job: only by what has really gone.
    fn count_cleared(&mut self, j: &Progress, ctx: &egui::Context) {
        if !matches!(j.kind, OpKind::Recycle | OpKind::Delete | OpKind::Undo) {
            return;
        }
        if j.kind == OpKind::Undo {
            // What came back is counted again.
            if self.space.binned > 0 && self.space.result.is_some() {
                self.space.rescan();
            }
            return;
        }
        let some = self.space.job_done(j, &mut self.tm);
        if j.kind == OpKind::Recycle {
            if !self.jobs.iter().any(|o| o.kind == OpKind::Recycle) {
                self.space.moving.clear();
            }
            if self.space.result.is_some() && some {
                self.space.count_bin(ctx);
            }
        }
    }

    /// Automatic update checks (an hour after the last one, then every six
    /// hours), and toasts for checks started from the menu.
    fn poll_update(&mut self, ctx: &egui::Context) {
        use crate::update::{self, Phase};
        if self.now >= self.update_next {
            self.update_next = self.now + 60.0;
            update::check_if_due(self.settings.update_prerelease, self.settings.auto_update, ctx.clone());
        }
        let st = update::state();
        if st.phase != self.update_seen {
            self.update_seen = st.phase.clone();
            let v = st.release.as_ref().map(|r| r.version.to_string()).unwrap_or_default();
            match &st.phase {
                Phase::UpToDate if st.manual => self.toast(format!("trees {} is the newest version", update::current())),
                Phase::Failed(e) if st.manual => self.toast(format!("Couldn't check for updates: {e}")),
                Phase::Available if st.manual && !update::can_install() => self.toast(format!("trees {v} is out: this copy came from a zip, so get it from the releases page")),
                Phase::Ready => self.toast(format!("trees {v} is ready: it installs when you close trees")),
                _ => {}
            }
        }
        if matches!(st.phase, Phase::Checking | Phase::Downloading(..)) {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
    }

    /// The status bar's update corner.
    fn update_status(th: Theme, ui: &mut egui::Ui, ctx: &egui::Context) {
        use crate::update::{self, Phase};
        let st = update::state();
        let v = st.release.as_ref().map(|r| r.version.to_string()).unwrap_or_default();
        match st.phase {
            Phase::Ready => {
                let b = egui::Button::new(RichText::new(format!("Restart to update to {v}")).color(Color32::WHITE).small()).fill(th.accent).corner_radius(10.0);
                if ui.add(b).on_hover_text("Closes trees, installs the update and opens trees again").clicked() {
                    update::install_on_exit(true);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Phase::Available => {
                let page = st.release.as_ref().map(|r| r.page.clone()).unwrap_or_else(|| update::RELEASES_PAGE.into());
                if ui.add(egui::Label::new(RichText::new(format!("trees {v} is out")).color(th.accent).small()).sense(Sense::click())).on_hover_text(&page).clicked() {
                    let _ = shell::open(Path::new(&page));
                }
            }
            Phase::Downloading(d, t) => {
                ui.label(RichText::new(format!("Downloading trees {v}… {:.0}%", d as f64 * 100.0 / t.max(1) as f64)).color(th.text_faint).small());
            }
            _ => {}
        }
    }

    /// Advance both players and draw their newest frames (before the views,
    /// so tiles can show this frame's picture).
    fn players(&mut self, frame: &mut eframe::Frame) {
        let Some(gl) = frame.gl().cloned() else { return };
        let now = self.now;
        if let Some(p) = &mut self.hover {
            p.tick(now);
            self.hover_tex = p.frame(&gl, frame, self.hover_px.0, self.hover_px.1, now);
        }
        if let Some(p) = &mut self.pane_player {
            p.tick(now);
            self.pane_tex = p.frame(&gl, frame, self.pane_px.0, self.pane_px.1, now);
        }
    }

    /// Start, switch or stop the hover preview after the views said what's under the mouse.
    fn settle_hover(&mut self, ctx: &egui::Context) {
        let wanted = if self.settings.hover_play { self.hover_wanted.take() } else { None };
        if wanted != self.hover_target {
            self.hover_target = wanted.clone();
            self.hover_since = self.now;
            self.hover_cloud.reset();
        }
        let Some(p) = self.hover.as_mut() else { return };
        match wanted {
            Some(w) => {
                if p.path.as_ref() != Some(&w) {
                    if self.now - self.hover_since >= crate::preview::HOVER_DELAY {
                        // mpv opens the file itself, and that would download
                        // an online-only one: play only what's here.
                        match self.hover_cloud.ask(&w, false, ctx) {
                            Some(false) => p.load(&w, self.now, self.settings.hover_sound, 10.0, false),
                            Some(true) => {
                                p.stop();
                                return;
                            }
                            None => {}
                        }
                    } else {
                        ctx.request_repaint_after(std::time::Duration::from_millis(60));
                    }
                }
                ctx.request_repaint();
            }
            None => p.stop(),
        }
    }

    pub fn hwnd_from(frame: &eframe::Frame) -> isize {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match frame.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(w)) => w.hwnd.get(),
            _ => 0,
        }
    }

    // ------------------------------------------------------------ actions

    fn apply(&mut self, a: Action, ctx: &egui::Context) {
        match a {
            Action::Open(p) => {
                // A pin on a server that's asleep: don't wait out the SMB timeout here.
                if self.dirs.gone(&p) {
                    self.toast(format!("{} isn't there right now (drive unplugged or server asleep?).", p.display()));
                    return;
                }
                // Looking for a folder on a drive that's off would hold the window up too.
                if let Some(d) = self.drives.iter().find(|d| d.reach == shell::Reach::Away && p.starts_with(&d.mount)) {
                    self.toast(format!("{} isn't answering right now (is the other computer off or asleep?).", d.label));
                    return;
                }
                if self.is_folder(&p) {
                    self.tab().view = TabView::Files;
                    self.tab().go(Location::Folder(p.clone()), ctx);
                    self.settings.remember_recent(&p);
                    self.save_soon();
                } else if App::opens_here(&p) {
                    self.open_picture(p, ctx);
                } else {
                    // Video and audio open in scrub when it's installed
                    // (Windows would hand an MP3 to Media Player).
                    let ext = entries::ext_of(&p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let media = matches!(entries::kind_at(&p, &name, &ext, false), entries::Kind::Video | entries::Kind::Audio);
                    let r = if media && shell::scrub_exe().is_some() { shell::open_in_scrub(&p) } else { shell::open(&p) };
                    if let Err(e) = r {
                        self.toast(format!("{e:#}"));
                    }
                }
            }
            Action::OpenNewTab(p) => {
                let mut t = Tab::new(Location::Folder(p)).sorted_by(self.settings.sort);
                t.reload(ctx);
                self.tabs.push(t);
            }
            Action::Navigate(loc) => {
                self.tab().view = TabView::Files;
                self.tab().go(loc, ctx);
            }
            Action::ContextMenu { extended } => {
                let paths = self.tab_ref().selected_paths();
                if paths.is_empty() {
                    return;
                }
                if right_click_opens_native(self.settings.menu.native_first, extended) && shell::native_menu_ok(&paths) {
                    self.fallback = None;
                    self.menu_pending = Some((Action::NativeMenu { extended, ours: true }, MENU_WAIT_FRAMES));
                    ctx.request_repaint();
                } else {
                    self.open_trees_menu(paths, ctx);
                }
            }
            Action::BackgroundMenu { extended } => {
                if self.target_dir().is_none() {
                    return;
                }
                if self.current_dir().is_some() && right_click_opens_native(self.settings.menu.native_first, extended) {
                    self.fallback = None;
                    self.menu_pending = Some((Action::BackgroundNative { extended }, MENU_WAIT_FRAMES));
                    ctx.request_repaint();
                } else {
                    self.open_trees_menu(Vec::new(), ctx);
                }
            }
            Action::ShellVerb { paths, verb } => {
                if let Err(e) = shell::run_verb(self.hwnd, &paths, &verb) {
                    self.toast(format!("{e:#}"));
                }
            }
            Action::DragOut(paths) => {
                egui::DragAndDrop::clear_payload(ctx);
                // Modal until the drop: Windows runs the drag (cursor, drag
                // image, the target's own copy/move) like Explorer does.
                if let Err(e) = shell::drag_out(self.hwnd, &paths) {
                    self.toast(format!("Couldn't drag out: {e:#}"));
                }
                self.drag_release = true;
                self.dragged_out = Some((paths, std::time::Instant::now()));
                ctx.request_repaint();
            }
            Action::NativeMenu { extended, ours } => {
                let paths = self.tab_ref().selected_paths();
                if paths.is_empty() {
                    return;
                }
                let devices: Vec<(String, String)> = crate::share::devices().into_iter().map(|d| (d.id, d.name)).collect();
                let sharing = shell::ShareItems { on: self.settings.share_on, devices: devices.iter().map(|d| d.1.clone()).collect() };
                match shell::context_menu(self.hwnd, &paths, extended, &sharing, ours) {
                    MenuOutcome::ShareLink => self.apply(Action::ShareLink(paths[0].clone()), ctx),
                    MenuOutcome::SendTo(i) => {
                        if let Some((id, _)) = devices.get(i) {
                            self.apply(Action::SendTo { path: paths[0].clone(), device: id.clone() }, ctx);
                        }
                    }
                    MenuOutcome::ShareOff => self.toast("Turn on Tools → Share on home network to send files to other computers"),
                    MenuOutcome::Rename => self.apply(Action::Rename(paths[0].clone()), ctx),
                    MenuOutcome::Delete => self.apply(Action::Recycle(paths), ctx),
                    MenuOutcome::AskClaude => self.apply(Action::AskClaude(paths), ctx),
                    MenuOutcome::Tags => self.apply(Action::TagPicker { paths, pos: None }, ctx),
                    MenuOutcome::TreeMap => self.apply(Action::TreeMap(paths[0].clone()), ctx),
                    MenuOutcome::Subtree => self.apply(Action::Subtree(paths[0].clone()), ctx),
                    MenuOutcome::Analyze => self.apply(Action::Analyze(paths[0].clone()), ctx),
                    MenuOutcome::Compress => self.apply(Action::Compress(paths), ctx),
                    MenuOutcome::Done(_) | MenuOutcome::Cancelled => {}
                    MenuOutcome::Unsupported => self.open_trees_menu(paths, ctx),
                }
            }
            Action::BackgroundNative { extended } => {
                let Some(dir) = self.current_dir() else { return };
                if shell::background_menu(self.hwnd, &dir, extended) == MenuOutcome::Unsupported {
                    self.open_trees_menu(Vec::new(), ctx);
                }
            }
            Action::Info(p) => {
                if let Ok(e) = Entry::from_path(&p) {
                    self.info = Some(InfoCard { entry: e, pos: ctx.pointer_latest_pos().unwrap_or(egui::pos2(200.0, 200.0)) });
                }
            }
            Action::DropOn { target, paths, copy } => {
                let paths: Vec<PathBuf> = paths.into_iter().filter(|p| p != &target && p.parent() != Some(&target)).collect();
                if !paths.is_empty() {
                    // Across drives a drag copies, like Explorer; Ctrl forces a copy.
                    let other_drive = paths[0].components().next() != target.components().next();
                    let kind = if copy || other_drive { OpKind::Copy } else { OpKind::Move };
                    self.start_job(kind, paths, Some(target));
                }
            }
            Action::Rename(p) => self.tab().start_rename(&p),
            Action::CommitRename => {
                let Some(r) = self.tab().rename.take() else { return };
                let old_name = r.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                if r.text.trim() == old_name || r.text.trim().is_empty() {
                    return;
                }
                self.let_go_below(std::slice::from_ref(&r.path));
                match fileops::rename(&r.path, r.text.trim()) {
                    Ok(newp) => {
                        self.thumbs.forget(&r.path);
                        let undo = self.undo.push(Undo::Renamed { from: r.path.clone(), to: newp.clone() });
                        self.shelves_follow_now(r.path, newp.clone(), undo, ctx);
                        let t = self.tab();
                        t.select_after_load = vec![newp];
                        t.reload(ctx);
                    }
                    Err(e) => self.toast(format!("{e:#}")),
                }
            }
            Action::Recycle(paths) => {
                if !paths.is_empty() {
                    self.hover_stop_if_in(&paths);
                    self.space.moving.extend(paths.iter().cloned());
                    self.start_job(OpKind::Recycle, paths, None);
                }
            }
            Action::DeleteForever(paths) => {
                if !paths.is_empty() {
                    self.confirm = Some(Confirm::DeleteForever(paths));
                }
            }
            Action::Copy | Action::Cut => {
                let cut = matches!(a, Action::Cut);
                let paths = self.tab_ref().selected_paths();
                if paths.is_empty() {
                    return;
                }
                shell::clipboard_set(self.hwnd, &paths, cut);
                let n = paths.len();
                self.clip = Some((paths, cut));
                self.toast(format!("{} {n} item{}", if cut { "Cut" } else { "Copied" }, if n == 1 { "" } else { "s" }));
            }
            Action::Paste => {
                let Some(dir) = self.target_dir() else {
                    self.no_target();
                    return;
                };
                let (paths, cut) = match shell::clipboard_get(self.hwnd).or_else(|| self.clip.clone()) {
                    Some(c) => c,
                    None => return,
                };
                if paths.is_empty() {
                    return;
                }
                self.start_job(if cut { OpKind::Move } else { OpKind::Copy }, paths, Some(dir));
            }
            Action::Undo => {
                if let Some(u) = self.undo.take(None) {
                    self.start_undo(u, Some(self.undo.taken));
                }
            }
            Action::UndoToast(b) => {
                let id = if let ToastButton::Undo(id) = b { Some(id) } else { None };
                let u = match b {
                    ToastButton::Undo(id) if self.undo.covered(id) => {
                        self.toast("Those files were changed again since. Undo the later change first (Ctrl+Z).");
                        return;
                    }
                    ToastButton::Undo(id) => self.undo.take(Some(id)),
                    ToastButton::TryAgain(u) => Some(u),
                };
                if let Some(u) = u {
                    self.start_undo(u, id);
                }
            }
            Action::NewFolder | Action::NewTextFile => {
                let Some(dir) = self.target_dir() else {
                    self.no_target();
                    return;
                };
                let r = if matches!(a, Action::NewFolder) { fileops::new_folder(&dir) } else { fileops::new_text_file(&dir) };
                match r {
                    Ok(p) => {
                        self.undo.push(Undo::Created(p.clone()));
                        let t = self.tab();
                        t.rename_after_load = Some(p);
                        t.reload(ctx);
                    }
                    Err(e) => self.toast(format!("{e:#}")),
                }
            }
            Action::Properties(paths) => {
                if let Err(e) = shell::properties(self.hwnd, &paths) {
                    // Elsewhere: trees' own info card.
                    if let Some(p) = paths.first() {
                        self.apply(Action::Info(p.clone()), ctx);
                    } else {
                        self.toast(format!("{e:#}"));
                    }
                }
            }
            Action::OpenWith(p) => {
                if let Err(e) = shell::open_with(self.hwnd, &p) {
                    self.toast(format!("{e:#}"));
                }
            }
            Action::ShareLink(p) => self.copy_share_link(&p, ctx),
            Action::SendTo { path, device } => self.send_to(&path, &device),
            Action::CopyPath(paths) => {
                let text = paths.iter().map(|p| if cfg!(windows) { format!("\"{}\"", p.display()) } else { p.display().to_string() }).collect::<Vec<_>>().join("\n");
                ctx.copy_text(text);
                self.toast("Path copied");
            }
            Action::Terminal(d) => {
                if let Err(e) = shell::open_terminal(&d) {
                    self.toast(format!("{e:#}"));
                }
            }
            Action::Reveal(p) => {
                if let Some(parent) = p.parent() {
                    let from_space = self.tab_ref().view == TabView::Space;
                    self.tab().view = TabView::Files;
                    let t = self.tab();
                    let depth = t.back.len();
                    t.go(Location::Folder(parent.to_path_buf()), ctx);
                    if from_space {
                        if t.back.len() == depth {
                            // Already in that folder: still give Back a step to return on.
                            t.back.push(t.loc.clone());
                        }
                        t.space_return = Some(t.back.len());
                    }
                    t.select_after_load = vec![p];
                }
            }
            Action::Pin(p) => {
                if !self.settings.pinned.contains(&p) {
                    self.settings.pinned.push(p);
                    self.save_soon();
                }
            }
            Action::Unpin(p) => {
                self.settings.pinned.retain(|x| x != &p);
                self.save_soon();
            }
            Action::OpenInScrub(p) => {
                if let Err(e) = shell::open_in_scrub(&p) {
                    self.toast(format!("{e:#}"));
                }
            }
            Action::Analyze(p) => {
                self.tab().view = TabView::Space;
                self.space.open(p, ctx);
            }
            Action::SelectAll => self.tab().select_all(),
            Action::Toast(s) => self.toast(s),
            Action::AskClaude(paths) => {
                // Anything the space screens know about it goes in the question.
                let context = paths.first().and_then(|p| self.space.dupe_of(p)).map(|d| format!("My disk tool lists it as a likely duplicate: {} copies of {}.", d.paths.len(), entries::human_size(d.size)));
                match crate::claude::ask(&paths, context.as_deref()) {
                    Ok(w) => self.toast(format!("Asking Claude in {w}")),
                    Err(e) => self.toast(format!("Couldn't open Claude: {e:#}")),
                }
            }
            Action::Library(kind) if self.drives.is_empty() && self.drives_rx.is_some() => {
                // Just started: the drives aren't listed yet.
                self.actions.push(Action::Library(kind));
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
            Action::Library(kind) => {
                let roots = shell::search_roots(&self.drives);
                let title = library_title(kind);
                let mut t = Tab::new(Location::Computer).sorted_by(self.settings.sort);
                t.start_library(kind, title, ctx, &roots);
                self.tabs.push(t);
                self.active = self.tabs.len() - 1;
            }
            Action::ShowLabel(q) => {
                let title = match &q {
                    LabelQuery::Tag(_, n) => format!("Tag: {n}"),
                    LabelQuery::Person(_, n) => format!("Person: {n}"),
                    LabelQuery::Favorites => "Favourites".to_string(),
                };
                // Looked up on the labels worker; the tab opens in show_label_files.
                if let Err(e) = self.labels.show_files(q, title) {
                    self.toast(e);
                }
            }
            Action::TagPicker { paths, pos } => {
                let pos = pos.or_else(|| ctx.pointer_latest_pos()).unwrap_or(egui::pos2(300.0, 200.0));
                if let Err(e) = self.labels.open_picker(&paths, pos) {
                    self.toast(e);
                }
            }
            Action::TagFiles { paths, tag } => {
                if let Err(e) = self.labels.set_tag_on(&paths, tag, true) {
                    self.toast(e);
                }
            }
            Action::Untag { paths, tag } => {
                if let Err(e) = self.labels.set_tag_on(&paths, tag, false) {
                    self.toast(e);
                }
            }
            Action::TreeMap(p) => {
                self.tm.open(p);
                self.tab().view = TabView::TreeMap;
            }
            Action::Subtree(p) => {
                let mut t = Tab::new(Location::Folder(p)).sorted_by(self.settings.sort);
                t.start_subtree(ctx);
                self.tabs.push(t);
                self.active = self.tabs.len() - 1;
            }
            Action::Compress(paths) => {
                if !paths.is_empty() {
                    self.estimate(&paths);
                    self.est_window = Some(paths);
                }
            }
            Action::PutOnShelf { shelf, paths } => self.put_on_shelf_asked(shelf, &paths, ctx),
            Action::TakeOffShelf { shelf, paths } => self.take_off_shelf_asked(shelf, paths, ctx),
            Action::ShowFiles { title, paths } => {
                let mut t = Tab::new(Location::Computer).sorted_by(self.settings.sort);
                t.show_list(title, paths.iter().filter_map(|p| entries::Entry::from_path(p).ok()).collect());
                t.resort(self.settings.sort, self.settings.show_hidden);
                self.tabs.push(t);
                self.active = self.tabs.len() - 1;
            }
        }
    }

    fn hover_stop_if_in(&mut self, paths: &[PathBuf]) {
        if let Some(p) = &mut self.hover {
            if p.path.as_ref().is_some_and(|x| paths.iter().any(|y| x.starts_with(y))) {
                p.stop();
            }
        }
        if let Some(p) = &mut self.pane_player {
            if p.path.as_ref().is_some_and(|x| paths.iter().any(|y| x.starts_with(y))) {
                p.stop();
            }
        }
    }

    // ------------------------------------------------------------ keyboard

    fn keyboard(&mut self, ctx: &egui::Context) {
        let mut typing = ctx.wants_keyboard_input();
        let (m, pressed, text) = ctx.input(|i| {
            let keys: Vec<Key> = i.events.iter().filter_map(|e| match e {
                egui::Event::Key { key, pressed: true, .. } => Some(*key),
                _ => None,
            }).collect();
            let text: String = i.events.iter().filter_map(|e| if let egui::Event::Text(t) = e { Some(t.clone()) } else { None }).collect();
            (i.modifiers, keys, text)
        });
        let cmd = m.command;
        for k in pressed.iter().copied() {
            // These work even while typing in the search or address box.
            match (k, cmd, m.shift, m.alt) {
                (Key::T, true, false, _) => {
                    let loc = self.tab_ref().loc.clone();
                    let mut t = Tab::new(loc).sorted_by(self.settings.sort);
                    t.reload(ctx);
                    self.tabs.push(t);
                    self.active = self.tabs.len() - 1;
                    continue;
                }
                (Key::W, true, _, _) => {
                    self.close_tab(self.active);
                    continue;
                }
                (Key::Tab, true, shift, _) => {
                    let n = self.tabs.len();
                    self.active = if shift { (self.active + n - 1) % n } else { (self.active + 1) % n };
                    continue;
                }
                (Key::L, true, _, _) | (Key::D, false, false, true) | (Key::F4, false, false, false) => {
                    self.address_edit = self.target_dir().map(|d| d.display().to_string());
                    continue;
                }
                (Key::Slash, true, _, _) => {
                    self.help.keys = !self.help.keys;
                    continue;
                }
                (Key::I, true, false, _) => {
                    self.toggle_insights();
                    continue;
                }
                (Key::F1, _, _, _) => {
                    self.feedback.load();
                    self.feedback.open = !self.feedback.open;
                    continue;
                }
                (Key::F, true, _, _) | (Key::E, true, _, _) | (Key::F3, false, _, _) => {
                    self.focus_search = true;
                    // The box has the keys from here on, even later in this
                    // frame (Ctrl+F then Ctrl+A mustn't select every file).
                    typing = true;
                    continue;
                }
                _ => {}
            }
            if typing {
                continue;
            }
            let tab = &mut self.tabs[self.active];
            let n = tab.visible.len();
            let cols = self.grid_cols.max(1);
            let details = self.settings.view == ViewMode::Details;
            let f = tab.focus;
            match k {
                Key::ArrowLeft if m.alt => tab.go_back(ctx),
                Key::ArrowRight if m.alt => tab.go_forward(ctx),
                Key::ArrowUp if m.alt => tab.go_up(ctx),
                Key::Backspace => tab.go_back(ctx),
                Key::ArrowDown if n > 0 => tab.move_focus(f.map(|f| f + if details { 1 } else { cols }).unwrap_or(0), m.shift),
                Key::ArrowUp if n > 0 => tab.move_focus(f.map(|f| f.saturating_sub(if details { 1 } else { cols })).unwrap_or(0), m.shift),
                Key::ArrowRight if n > 0 && !details => tab.move_focus(f.map(|f| f + 1).unwrap_or(0), m.shift),
                Key::ArrowLeft if n > 0 && !details => tab.move_focus(f.map(|f| f.saturating_sub(1)).unwrap_or(0), m.shift),
                Key::Home if n > 0 => tab.move_focus(0, m.shift),
                Key::End if n > 0 => tab.move_focus(n - 1, m.shift),
                Key::PageDown if n > 0 => tab.move_focus(f.unwrap_or(0) + if details { 20 } else { cols * 4 }, m.shift),
                Key::PageUp if n > 0 => tab.move_focus(f.unwrap_or(0).saturating_sub(if details { 20 } else { cols * 4 }), m.shift),
                Key::Enter if m.alt => {
                    let p = tab.selected_paths();
                    self.actions.push(Action::Properties(p));
                }
                Key::Enter => {
                    let mut picture = false;
                    for e in tab.selected_entries() {
                        // The first picture shows; the arrows go to the others.
                        if !e.is_dir && App::opens_here(&e.path) && std::mem::replace(&mut picture, true) {
                            continue;
                        }
                        self.actions.push(Action::Open(e.path.clone()));
                        if e.is_dir {
                            break;
                        }
                    }
                }
                Key::F2 => {
                    if let Some(p) = tab.selected_paths().first() {
                        self.actions.push(Action::Rename(p.clone()));
                    }
                }
                Key::Delete if m.shift => self.actions.push(Action::DeleteForever(tab.selected_paths())),
                Key::Delete => self.actions.push(Action::Recycle(tab.selected_paths())),
                Key::A if cmd => tab.select_all(),
                Key::C if cmd && m.shift => self.actions.push(Action::CopyPath(tab.selected_paths())),
                Key::C if cmd => self.actions.push(Action::Copy),
                Key::X if cmd => self.actions.push(Action::Cut),
                Key::V if cmd => self.actions.push(Action::Paste),
                Key::Z if cmd => self.actions.push(Action::Undo),
                Key::N if cmd && m.shift => self.actions.push(Action::NewFolder),
                Key::F5 => tab.reload(ctx),
                Key::Escape => {
                    if tab.search.is_some() {
                        tab.reload(ctx);
                    } else {
                        tab.selected.clear();
                    }
                    self.info = None;
                }
                Key::Space if !cmd => {
                    if let Some(p) = &mut self.pane_player {
                        if p.path.is_some() {
                            p.toggle_pause();
                        }
                    }
                }
                Key::M if !cmd => {
                    if let Some(p) = &mut self.hover {
                        if p.path.is_some() {
                            p.toggle_sound();
                            self.settings.hover_sound = !p.muted;
                        }
                    }
                }
                _ => {}
            }
        }
        // Type-ahead: letters jump to a matching name.
        let hover_playing = self.hover.as_ref().is_some_and(|p| p.path.is_some());
        if !typing && !cmd && !m.alt && type_ahead_takes(&text, hover_playing) {
            let now = self.now;
            self.tab().type_ahead(&text, now);
        }
        // Mouse back/forward buttons.
        let (b4, b5) = ctx.input(|i| (i.pointer.button_pressed(egui::PointerButton::Extra1), i.pointer.button_pressed(egui::PointerButton::Extra2)));
        if b4 {
            self.tab().go_back(ctx);
        }
        if b5 {
            self.tab().go_forward(ctx);
        }
    }

    fn close_tab(&mut self, i: usize) {
        if self.tabs.len() <= 1 {
            return;
        }
        if i >= self.tabs.len() {
            return;
        }
        self.tabs.remove(i);
        (self.active, self.tab_pins) = crate::tabstrip::after_close(self.active, self.tab_pins, i, self.tabs.len());
    }

    // ------------------------------------------------------------ chrome

    /// Tabs: click to switch, drag to reorder, middle-click or × to close,
    /// right-click for close others / duplicate / pin. Pinned tabs sit first,
    /// icon only, and stay when others are closed.
    fn tab_strip(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        use crate::tabstrip;
        enum Cmd {
            Activate(usize),
            Close(usize),
            CloseOthers(usize),
            CloseRight(usize),
            Duplicate(usize),
            Pin(usize),
            Move(usize, usize),
            New,
        }
        let th = self.theme;
        let n = self.tabs.len();
        self.tab_pins = self.tab_pins.min(n);
        let pins = self.tab_pins;
        const PIN_W: f32 = 40.0;
        const GAP: f32 = 4.0;
        let mut cmd: Option<Cmd> = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            // Everything fits down to 96 px a tab; past that the strip scrolls
            // and the + stays put (hunt A A7).
            let room = (ui.available_width() - 34.0).max(100.0);
            let unpinned = n - pins;
            let w = tabstrip::tab_width(room - pins as f32 * (PIN_W + GAP) - unpinned as f32 * GAP, unpinned, 96.0, 190.0);
            let mut edges: Vec<(f32, f32)> = Vec::with_capacity(n);
            let (mut dragging, mut dropped) = (None, None);
            egui::ScrollArea::horizontal().id_salt("tab-strip").max_width(room).auto_shrink([true, true]).scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = GAP;
                    for (i, t) in self.tabs.iter().enumerate() {
                        let active = i == self.active;
                        let pinned = i < pins;
                        let title = t.title();
                        let tw = if pinned { PIN_W } else { w };
                        let (rect, resp) = ui.allocate_exact_size(vec2(tw, 30.0), Sense::click_and_drag());
                        edges.push((rect.left(), rect.right()));
                        let bg = if active { th.bg } else if resp.hovered() { th.hover } else { Color32::TRANSPARENT };
                        ui.painter().rect_filled(rect, CornerRadius { nw: 8, ne: 8, sw: 0, se: 0 }, bg);
                        let ir = if pinned { egui::Rect::from_center_size(rect.center(), vec2(16.0, 16.0)) } else { egui::Rect::from_min_size(rect.min + vec2(10.0, 8.0), vec2(14.0, 14.0)) };
                        if t.view != TabView::Files {
                            icons::paint(ui.painter(), ir, Icon::Pie, th.accent);
                        } else {
                            icons::folder(ui.painter(), ir, th.folder);
                        }
                        // About 7 px a character at 12.5 pt; room for the ×.
                        let chars = (((tw - 58.0) / 7.0).floor() as usize).max(4);
                        let cut = !pinned && title.chars().count() > chars;
                        if !pinned {
                            ui.painter().text(rect.left_center() + vec2(30.0, 0.0), egui::Align2::LEFT_CENTER, truncate(&title, chars), egui::FontId::proportional(12.5), if active { th.text } else { th.text_weak });
                        }
                        if n > 1 && !pinned && (resp.hovered() || active) {
                            let xr = egui::Rect::from_center_size(rect.right_center() - vec2(14.0, 0.0), vec2(18.0, 18.0));
                            let xresp = ui.interact(xr, resp.id.with("x"), Sense::click());
                            if xresp.hovered() {
                                ui.painter().rect_filled(xr, CornerRadius::same(5), th.hover);
                            }
                            icons::paint(ui.painter(), xr.shrink(4.0), Icon::Close, th.text_weak);
                            if xresp.clicked() {
                                cmd = Some(Cmd::Close(i));
                            }
                        }
                        let resp = if pinned || cut { resp.on_hover_text(if pinned { format!("{title} (pinned)") } else { title.clone() }) } else { resp };
                        if resp.clicked() && cmd.is_none() {
                            cmd = Some(Cmd::Activate(i));
                        }
                        if resp.middle_clicked() && !pinned {
                            cmd = Some(Cmd::Close(i));
                        }
                        if resp.dragged() {
                            dragging = Some(i);
                        }
                        if resp.drag_stopped() {
                            dropped = Some(i);
                        }
                        resp.context_menu(|ui| {
                            ui.set_min_width(190.0);
                            if ui.button("New tab").clicked() {
                                cmd = Some(Cmd::New);
                                ui.close_menu();
                            }
                            if ui.button("Duplicate").clicked() {
                                cmd = Some(Cmd::Duplicate(i));
                                ui.close_menu();
                            }
                            if ui.button(if pinned { "Unpin tab" } else { "Pin tab" }).clicked() {
                                cmd = Some(Cmd::Pin(i));
                                ui.close_menu();
                            }
                            ui.separator();
                            if ui.add_enabled(n > 1, egui::Button::new("Close tab").shortcut_text("Ctrl+W")).clicked() {
                                cmd = Some(Cmd::Close(i));
                                ui.close_menu();
                            }
                            if ui.add_enabled(!tabstrip::others(n, pins, i).is_empty(), egui::Button::new("Close other tabs")).clicked() {
                                cmd = Some(Cmd::CloseOthers(i));
                                ui.close_menu();
                            }
                            if ui.add_enabled(!tabstrip::to_the_right(n, pins, i).is_empty(), egui::Button::new("Close tabs to the right")).clicked() {
                                cmd = Some(Cmd::CloseRight(i));
                                ui.close_menu();
                            }
                        });
                    }
                });
            });
            // Drag to reorder: a line shows where the tab will go.
            let x = ctx.input(|i| i.pointer.interact_pos().or(i.pointer.latest_pos())).map(|p| p.x);
            if let (Some(from), Some(x)) = (dragging.or(dropped), x) {
                let to = tabstrip::drop_target(&edges, pins, from, x);
                if dropped.is_some() {
                    if to != from {
                        cmd = Some(Cmd::Move(from, to));
                    }
                } else if to != from {
                    let slot = tabstrip::marker_slot(from, to);
                    let lx = if slot == 0 { edges[0].0 - GAP * 0.5 } else if slot >= edges.len() { edges[edges.len() - 1].1 + GAP * 0.5 } else { (edges[slot - 1].1 + edges[slot].0) * 0.5 };
                    let r = ui.min_rect();
                    ui.painter().line_segment([egui::pos2(lx, r.top() + 3.0), egui::pos2(lx, r.bottom() - 1.0)], Stroke::new(2.0_f32, th.accent));
                }
            }
            if icons::button(ui, Icon::Plus, 26.0, false, true, "New tab (Ctrl+T)").clicked() {
                cmd = Some(Cmd::New);
            }
        });
        match cmd {
            Some(Cmd::Activate(i)) => self.active = i,
            Some(Cmd::Close(i)) => self.close_tab(i),
            Some(Cmd::CloseOthers(i)) => {
                for j in tabstrip::others(n, pins, i) {
                    self.close_tab(j);
                }
            }
            Some(Cmd::CloseRight(i)) => {
                for j in tabstrip::to_the_right(n, pins, i) {
                    self.close_tab(j);
                }
            }
            Some(Cmd::Duplicate(i)) => {
                let mut t = Tab::new(self.tabs[i].loc.clone()).sorted_by(self.settings.sort);
                t.reload(ctx);
                let at = (i + 1).max(self.tab_pins);
                self.tabs.insert(at, t);
                self.active = at;
            }
            Some(Cmd::Pin(i)) => tabstrip::toggle_pin(&mut self.tabs, &mut self.active, &mut self.tab_pins, i),
            Some(Cmd::Move(from, to)) => tabstrip::move_tab(&mut self.tabs, &mut self.active, from, to),
            Some(Cmd::New) => {
                let loc = self.tab_ref().loc.clone();
                let mut t = Tab::new(loc).sorted_by(self.settings.sort);
                t.reload(ctx);
                self.tabs.push(t);
                self.active = self.tabs.len() - 1;
            }
            None => {}
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let th = self.theme;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let (can_back, can_fwd) = (self.tab_ref().can_go_back(), !self.tab_ref().forward.is_empty());
            let can_up = self.tab_ref().loc != Location::Computer;
            if icons::button(ui, Icon::Back, 30.0, false, can_back, "Back (Alt+Left)").clicked() {
                self.tab().go_back(ctx);
            }
            if icons::button(ui, Icon::Forward, 30.0, false, can_fwd, "Forward (Alt+Right)").clicked() {
                self.tab().go_forward(ctx);
            }
            if icons::button(ui, Icon::Up, 30.0, false, can_up, "Up (Alt+Up)").clicked() {
                self.tab().go_up(ctx);
            }
            if icons::button(ui, Icon::Refresh, 30.0, false, true, "Refresh (F5)").clicked() {
                self.tab().reload(ctx);
                self.refresh_drives();
                self.dirs.invalidate();
            }
            ui.add_space(8.0);
            // A narrow window folds the less used buttons into a "more" menu
            // so nothing is cut off (hunt A A8).
            let narrow = ui.available_width() < 1000.0;
            let (right_w, search_w) = if narrow { (300.0, 170.0) } else { (620.0, 240.0) };
            let addr_w = (ui.available_width() - right_w).max(120.0);
            self.address_bar(ui, ctx, addr_w);
            ui.add_space(8.0);
            self.search_box(ui, ctx, search_w);
            ui.add_space(6.0);
            let v = self.settings.view;
            if narrow {
                if icons::button(ui, Icon::Grid, 30.0, v == ViewMode::Grid, true, "Thumbnails").clicked() {
                    self.settings.view = ViewMode::Grid;
                    self.save_soon();
                }
                if icons::button(ui, Icon::List, 30.0, v == ViewMode::Details, true, "Details").clicked() {
                    self.settings.view = ViewMode::Details;
                    self.save_soon();
                }
                self.toolbar_more(ui);
                return;
            }
            if icons::button(ui, Icon::Grid, 30.0, v == ViewMode::Grid, true, "Thumbnails").clicked() {
                self.settings.view = ViewMode::Grid;
                self.save_soon();
            }
            if icons::button(ui, Icon::List, 30.0, v == ViewMode::Details, true, "Details").clicked() {
                self.settings.view = ViewMode::Details;
                self.save_soon();
            }
            if icons::button(ui, Icon::Eye, 30.0, self.settings.show_hidden, true, "Show hidden items").clicked() {
                self.settings.show_hidden = !self.settings.show_hidden;
                let h = self.settings.show_hidden;
                for t in &mut self.tabs {
                    t.refilter(h);
                }
                self.save_soon();
            }
            if icons::button(ui, Icon::Pane, 30.0, self.settings.preview_pane, true, "Preview pane").clicked() {
                self.settings.preview_pane = !self.settings.preview_pane;
                self.save_soon();
            }
            let space_on = self.tab_ref().view == TabView::Space;
            if icons::button(ui, Icon::Pie, 30.0, space_on, true, "What's using space here").clicked() {
                if space_on {
                    self.tab().view = TabView::Files;
                } else if let Some(d) = self.target_dir() {
                    self.actions.push(Action::Analyze(d));
                } else if let Some(d) = self.drives.first() {
                    self.actions.push(Action::Analyze(d.mount.clone()));
                }
            }
            self.theme_menu(ui, ctx);
            let (done, total, _) = self.feedback.counts();
            let label = if done == 0 { "Feedback".to_string() } else { format!("Feedback {done}/{total}") };
            if ui.add(egui::Button::new(RichText::new(label).color(Color32::WHITE).size(12.5)).fill(th.accent).corner_radius(13.0)).on_hover_text("Things to test, and notes for the developer (F1)").clicked() {
                self.feedback.load();
                self.feedback.open = !self.feedback.open;
            }
        });
    }

    /// The toolbar's "more" menu in a narrow window: the buttons that don't fit.
    fn toolbar_more(&mut self, ui: &mut egui::Ui) {
        ui.menu_button(RichText::new("…").size(16.0), |ui| {
            let mut hidden = self.settings.show_hidden;
            if ui.checkbox(&mut hidden, "Show hidden items").changed() {
                self.settings.show_hidden = hidden;
                for t in &mut self.tabs {
                    t.refilter(hidden);
                }
                self.save_soon();
            }
            let mut pane = self.settings.preview_pane;
            if ui.checkbox(&mut pane, "Preview pane").changed() {
                self.settings.preview_pane = pane;
                self.save_soon();
            }
            if ui.button("What's using space here").clicked() {
                if self.tab_ref().view == TabView::Space {
                    self.tab().view = TabView::Files;
                } else if let Some(d) = self.target_dir().or_else(|| self.drives.first().map(|d| d.mount.clone())) {
                    self.actions.push(Action::Analyze(d));
                }
                ui.close_menu();
            }
            if ui.button("Feedback (F1)").clicked() {
                self.feedback.load();
                self.feedback.open = !self.feedback.open;
                ui.close_menu();
            }
            ui.label(RichText::new("Themes: View → Theme").color(self.theme.text_faint).small());
        })
        .response
        .on_hover_text("More");
    }

    /// Folder insights on or off (they live in the right pane, so turning
    /// them on shows the pane too).
    pub fn toggle_insights(&mut self) {
        self.settings.insights = !self.settings.insights;
        if self.settings.insights {
            self.settings.preview_pane = true;
        }
        self.save_soon();
    }

    pub fn set_sort(&mut self, k: crate::entries::SortKey) {
        self.settings.extra_sort = None;
        let s = &mut self.settings.sort;
        if s.key == k {
            s.descending = !s.descending;
        } else {
            s.key = k;
            // Dates and sizes read best biggest/newest first.
            s.descending = matches!(k, crate::entries::SortKey::Modified | crate::entries::SortKey::Size | crate::entries::SortKey::Created);
        }
        let (s, h) = (self.settings.sort, self.settings.show_hidden);
        for t in &mut self.tabs {
            t.resort(s, h);
        }
        self.save_soon();
    }

    fn address_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, width: f32) {
        let th = self.theme;
        let h = 30.0;
        if let Some(text) = &mut self.address_edit {
            let resp = ui.add_sized(vec2(width, h), egui::TextEdit::singleline(text).margin(vec2(10.0, 6.0)).hint_text("Type a path"));
            if !resp.has_focus() && !resp.lost_focus() {
                resp.request_focus();
            }
            if resp.lost_focus() {
                let go = ui.input(|i| i.key_pressed(Key::Enter));
                let typed = text.clone();
                self.address_edit = None;
                if go {
                    let cur = self.target_dir().unwrap_or_default();
                    let p = entries::resolve_typed_path(&typed, &cur);
                    use crate::dircache::{as_folder, soon, Seen};
                    let seen = match self.known_folder(&p) {
                        Some(true) => Some(Seen::Folder),
                        _ => soon(&p),
                    };
                    if as_folder(&p, seen) {
                        self.actions.push(Action::Open(p));
                    } else if seen == Some(Seen::Missing) {
                        self.toast(format!("Windows can't find '{typed}'."));
                    } else {
                        self.actions.push(Action::Reveal(p));
                    }
                }
            }
            return;
        }
        let (rect, resp) = ui.allocate_exact_size(vec2(width, h), Sense::click());
        ui.painter().rect_filled(rect, CornerRadius::same(8), ui.visuals().extreme_bg_color);
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink2(vec2(6.0, 2.0))).layout(Layout::left_to_right(Align::Center)));
        child.spacing_mut().item_spacing.x = 0.0;
        let loc = self.tab_ref().loc.clone();
        let mut crumbs: Vec<(String, Location)> = vec![("This PC".into(), Location::Computer)];
        // A search of every drive sits under This PC, not the folder it was typed in.
        let all_drives = self.tab_ref().search.as_ref().is_some_and(|s| s.everywhere);
        if let (Location::Folder(p), false) = (&loc, all_drives) {
            crumbs.extend(entries::crumbs(p).into_iter().map(|(l, p)| (l, Location::Folder(p))));
        }
        if let Some(s) = loc.shelf().filter(|_| !all_drives) {
            crumbs.push((s.name.clone(), loc.clone()));
        }
        if let Some(s) = &self.tab_ref().search {
            crumbs.push((format!("Search results for \"{}\"", s.query), loc.clone()));
        }
        // Keep the end visible: drop leading crumbs that don't fit.
        let avail = rect.width() - 20.0;
        let est = |s: &str| s.chars().count() as f32 * 7.4 + 26.0;
        let mut start = 0;
        while start + 1 < crumbs.len() && crumbs[start..].iter().map(|c| est(&c.0)).sum::<f32>() > avail {
            start += 1;
        }
        if start > 0 {
            child.label(RichText::new("…").color(th.text_faint));
        }
        let n = crumbs.len();
        for (i, (label, target)) in crumbs.into_iter().enumerate().skip(start) {
            let last = i + 1 == n;
            let r = child.add(egui::Button::new(RichText::new(&label).color(if last { th.text } else { th.text_weak })).frame(false).min_size(vec2(0.0, 24.0)));
            if r.clicked() && !last {
                self.actions.push(Action::Navigate(target.clone()));
            }
            if let Location::Folder(p) = &target {
                let payload_target = p.clone();
                if let Some(paths) = r.dnd_release_payload::<crate::browser::DragFiles>() {
                    let copy = ctx.input(|i| i.modifiers.ctrl);
                    self.actions.push(Action::DropOn { target: payload_target, paths: paths.0.clone(), copy });
                }
            }
            if !last {
                let (cr, _) = child.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                icons::paint(child.painter(), cr.shrink(2.0), Icon::Forward, th.text_faint);
            }
        }
        if resp.clicked() {
            self.address_edit = self.target_dir().map(|d| d.display().to_string());
        }
    }

    /// The toolbar's theme button: every theme with its colors, click to wear it.
    fn theme_menu(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let th = self.theme;
        let r = icons::button(ui, if th.dark { Icon::Moon } else { Icon::Sun }, 30.0, false, true, "Theme");
        let id = ui.make_persistent_id("theme-menu");
        if r.clicked() {
            ui.memory_mut(|m| m.toggle_popup(id));
        }
        let mut pick = None;
        egui::popup_below_widget(ui, id, &r, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
            ui.set_min_width(230.0);
            ui.label(RichText::new("Theme").strong());
            egui::ScrollArea::vertical().max_height(ctx.screen_rect().height() - 160.0).show(ui, |ui| {
                for t in Theme::all() {
                    let on = t.name == th.name;
                    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
                    if on || resp.hovered() {
                        ui.painter().rect_filled(rect, CornerRadius::same(6), if on { th.selected } else { th.hover });
                    }
                    // Swatch: the theme's background with its accent sweep.
                    let sw = egui::Rect::from_min_size(rect.min + vec2(6.0, 6.0), vec2(44.0, 18.0));
                    ui.painter().rect_filled(sw, CornerRadius::same(4), t.bg);
                    let strip = egui::Rect::from_min_max(egui::pos2(sw.left() + 4.0, sw.center().y - 2.0), egui::pos2(sw.right() - 4.0, sw.center().y + 3.0));
                    let n = 12;
                    for k in 0..n {
                        let f0 = k as f32 / n as f32;
                        let seg = egui::Rect::from_min_max(egui::pos2(strip.left() + strip.width() * f0, strip.top()), egui::pos2(strip.left() + strip.width() * (f0 + 1.0 / n as f32), strip.bottom()));
                        ui.painter().rect_filled(seg, CornerRadius::ZERO, t.sample(f0));
                    }
                    ui.painter().rect_stroke(sw, CornerRadius::same(4), Stroke::new(1.0_f32, th.line), egui::StrokeKind::Inside);
                    ui.painter().text(egui::pos2(sw.right() + 10.0, rect.center().y), egui::Align2::LEFT_CENTER, t.name, egui::FontId::proportional(13.5), th.text);
                    if resp.clicked() {
                        pick = Some(t);
                    }
                }
            });
        });
        if let Some(t) = pick {
            self.set_theme(t, ctx);
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        let cur = self.tab_ref().loc.clone();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(6.0);
            section(ui, &th, "Places");
            let places: Vec<(Icon, &str, Option<PathBuf>)> = vec![
                (Icon::Home, "Home", dirs::home_dir()),
                (Icon::Desktop, "Desktop", dirs::desktop_dir()),
                (Icon::Documents, "Documents", dirs::document_dir()),
                (Icon::Downloads, "Downloads", dirs::download_dir()),
                (Icon::Pictures, "Pictures", dirs::picture_dir()),
                (Icon::Music, "Music", dirs::audio_dir()),
                (Icon::Videos, "Videos", dirs::video_dir()),
            ];
            for (icon, label, p) in places {
                let Some(p) = p.filter(|p| self.dirs.is_dir(p)) else { continue };
                let on = cur.folder() == Some(&p);
                let r = side_item(ui, &th, icon, label, on, None);
                self.side_item_actions(&r, &p);
            }
            ui.add_space(8.0);
            section(ui, &th, "Pinned");
            if self.settings.pinned.is_empty() {
                ui.label(RichText::new("Right-click a folder → Pin, or drag one here.").color(th.text_faint).small());
                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
                let _ = r;
                if let Some(p) = resp.dnd_release_payload::<crate::browser::DragFiles>() {
                    let pins: Vec<Action> = self.only_folders(&p.0).into_iter().map(Action::Pin).collect();
                    self.actions.extend(pins);
                }
            }
            let mut reorder = None;
            for (i, p) in self.settings.pinned.clone().into_iter().enumerate() {
                let label = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string());
                let on = cur.folder() == Some(&p);
                let r = side_item(ui, &th, Icon::Star, &label, on, None);
                let r = if self.dirs.is_dir(&p) { r } else { r.on_hover_text("This folder isn't there right now (drive unplugged?)") };
                if r.drag_started() {
                    r.dnd_set_drag_payload(SideDrag(i));
                }
                if let Some(d) = r.dnd_release_payload::<SideDrag>() {
                    reorder = Some((d.0, i));
                }
                if let Some(d) = r.dnd_hover_payload::<SideDrag>() {
                    if d.0 != i {
                        let y = if d.0 > i { r.rect.top() } else { r.rect.bottom() };
                        ui.painter().hline(r.rect.x_range(), y, Stroke::new(2.0_f32, th.accent));
                    }
                }
                self.side_item_actions(&r, &p);
                let groups: Vec<String> = self.settings.groups.iter().map(|g| g.name.clone()).collect();
                r.context_menu(|ui| {
                    if ui.button("Unpin").clicked() {
                        self.actions.push(Action::Unpin(p.clone()));
                        ui.close_menu();
                    }
                    for (gi, g) in groups.iter().enumerate() {
                        if ui.button(format!("Add to group \"{g}\"")).clicked() {
                            self.group_add(gi, std::slice::from_ref(&p));
                            ui.close_menu();
                        }
                    }
                });
            }
            if let Some((from, to)) = reorder {
                crate::settings::move_item(&mut self.settings.pinned, from, to);
                self.save_soon();
            }
            self.groups_section(ui, &th);
            self.shelves_section(ui, &th);
            self.labels_section(ui, &th);
            ui.add_space(8.0);
            section(ui, &th, "Libraries");
            let lib_now = self.tab_ref().search.as_ref().and_then(|s| s.library);
            for (icon, kind) in [(Icon::Videos, entries::Kind::Video), (Icon::Music, entries::Kind::Audio), (Icon::Pictures, entries::Kind::Image), (Icon::Documents, entries::Kind::Document)] {
                let r = side_item(ui, &th, icon, library_title(kind), lib_now == Some(kind), None).on_hover_text("Every one on this PC, in one list. Narrow it down by folder at the top.");
                if r.clicked() {
                    // Switch to its tab if one's open.
                    if let Some(i) = self.tabs.iter().position(|t| t.search.as_ref().and_then(|s| s.library) == Some(kind)) {
                        self.active = i;
                    } else {
                        self.actions.push(Action::Library(kind));
                    }
                }
            }
            ui.add_space(8.0);
            section(ui, &th, "Drives");
            let on = cur == Location::Computer;
            if side_item(ui, &th, Icon::Desktop, "This PC", on, None).clicked() {
                self.actions.push(Action::Navigate(Location::Computer));
            }
            for d in self.drives.clone() {
                let on = cur.folder() == Some(&d.mount);
                let r = side_item(ui, &th, Icon::Drive, &d.label, on, d.used());
                let share = d.share.as_ref().map(|s| format!("\n{s}")).unwrap_or_default();
                let r = r.on_hover_text(format!("{}{share}\n{}", d.label, d.space_text()));
                self.side_item_actions(&r, &d.mount);
            }
            ui.add_space(8.0);
            section(ui, &th, "Storage");
            let space_on = self.tab_ref().view == TabView::Space;
            if side_item(ui, &th, Icon::Pie, "What's using space", space_on, None).clicked() {
                // Back to the last scan if there is one; else this folder.
                let target = self.space.target.clone().or_else(|| self.current_dir()).or_else(|| self.drives.first().map(|d| d.mount.clone()));
                if let Some(t) = target {
                    self.actions.push(Action::Analyze(t));
                }
            }
            if side_item(ui, &th, Icon::Trash, "Recycle Bin", false, None).clicked() {
                if let Some(t) = shell::trash_folder() {
                    self.actions.push(Action::Open(t));
                } else if let Err(e) = shell::open_recycle_bin() {
                    self.actions.push(Action::Toast(format!("{e:#}")));
                }
            }
            ui.add_space(12.0);
        });
    }

    /// Groups: named sets of folders that open together as tabs.
    fn groups_section(&mut self, ui: &mut egui::Ui, th: &Theme) {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            section(ui, th, "Groups");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icons::button(ui, Icon::Plus, 20.0, false, true, "Save the open tabs as a group").clicked() {
                    let paths: Vec<PathBuf> = self.tabs.iter().filter_map(|t| t.loc.saved()).collect();
                    let name = format!("Group {}", self.settings.groups.len() + 1);
                    self.settings.groups.push(crate::settings::Group { name: name.clone(), paths });
                    self.group_edit = Some((self.settings.groups.len() - 1, name));
                    self.save_soon();
                }
            });
        });
        if self.settings.groups.is_empty() {
            ui.label(RichText::new("Open the folders you use together in tabs, then + saves them as a group.").color(th.text_faint).small());
            return;
        }
        let mut remove = None;
        let mut reorder = None;
        for (gi, g) in self.settings.groups.clone().into_iter().enumerate() {
            if let Some((ei, text)) = &mut self.group_edit {
                if *ei == gi {
                    let r = ui.add(egui::TextEdit::singleline(text).desired_width(f32::INFINITY));
                    if !r.has_focus() && !r.lost_focus() {
                        r.request_focus();
                    }
                    if r.lost_focus() {
                        let name = text.trim().to_string();
                        if !name.is_empty() {
                            self.settings.groups[gi].name = name;
                            self.save_soon();
                        }
                        self.group_edit = None;
                    }
                    continue;
                }
            }
            let r = side_item(ui, th, Icon::Folder, &format!("{}  ·  {}", g.name, g.paths.len()), false, None);
            let tip = g.paths.iter().map(|p| self.saved_name(p)).collect::<Vec<_>>().join("\n");
            let r = r.on_hover_text(format!("Opens these as tabs:\n{tip}"));
            if r.clicked() {
                self.open_group(&g, false);
            }
            if r.drag_started() {
                r.dnd_set_drag_payload(SideDrag(1000 + gi));
            }
            if let Some(d) = r.dnd_release_payload::<SideDrag>() {
                if d.0 >= 1000 {
                    reorder = Some((d.0 - 1000, gi));
                } else if let Some(p) = self.settings.pinned.get(d.0).cloned() {
                    self.group_add(gi, &[p]);
                }
            }
            if let Some(p) = r.dnd_release_payload::<crate::browser::DragFiles>() {
                let dirs = self.only_folders(&p.0);
                self.group_add(gi, &dirs);
            }
            let here = self.current_dir();
            r.context_menu(|ui| {
                if ui.button("Open as tabs").clicked() {
                    self.open_group(&g, false);
                    ui.close_menu();
                }
                if ui.button("Open instead of the current tabs").clicked() {
                    self.open_group(&g, true);
                    ui.close_menu();
                }
                if let Some(h) = &here {
                    if !g.paths.contains(h) && ui.button("Add this folder").clicked() {
                        self.group_add(gi, std::slice::from_ref(h));
                        ui.close_menu();
                    }
                }
                if ui.button("Replace with the open tabs").clicked() {
                    self.settings.groups[gi].paths = self.tabs.iter().filter_map(|t| t.loc.saved()).collect();
                    self.save_soon();
                    ui.close_menu();
                }
                ui.menu_button("Remove a folder", |ui| {
                    for p in &g.paths {
                        if ui.button(self.saved_name(p)).clicked() {
                            self.settings.groups[gi].paths.retain(|x| x != p);
                            self.save_soon();
                            ui.close_menu();
                        }
                    }
                });
                if ui.button("Rename").clicked() {
                    self.group_edit = Some((gi, g.name.clone()));
                    ui.close_menu();
                }
                if ui.button("Delete group").clicked() {
                    remove = Some(gi);
                    ui.close_menu();
                }
            });
        }
        if let Some((from, to)) = reorder {
            crate::settings::move_item(&mut self.settings.groups, from, to);
            self.save_soon();
        }
        if let Some(i) = remove {
            self.settings.groups.remove(i);
            self.save_soon();
        }
    }

    fn group_add(&mut self, gi: usize, paths: &[PathBuf]) {
        if let Some(g) = self.settings.groups.get_mut(gi) {
            for p in paths {
                if !g.paths.contains(p) {
                    g.paths.push(p.clone());
                }
            }
            self.save_soon();
        }
    }

    /// Open every folder of a group in its own tab (skipping ones already
    /// open), or swap the current tabs for them.
    fn open_group(&mut self, g: &crate::settings::Group, replace: bool) {
        let ctx = (*self.repaint).clone();
        if replace {
            self.tabs.clear();
            self.tab_pins = 0;
        }
        let mut first = None;
        for p in &g.paths {
            let Some(loc) = Location::saved_shelf(p, &self.settings.shelves).or_else(|| (!p.to_string_lossy().starts_with("shelf:") && self.dirs.is_dir(p)).then(|| Location::Folder(p.clone()))) else { continue };
            if let Some(i) = self.tabs.iter().position(|t| t.loc.saved() == loc.saved()) {
                first.get_or_insert(i);
                continue;
            }
            let mut t = Tab::new(loc).sorted_by(self.settings.sort);
            t.reload(&ctx);
            self.tabs.push(t);
            first.get_or_insert(self.tabs.len() - 1);
        }
        if self.tabs.is_empty() {
            let mut t = Tab::new(Location::Computer).sorted_by(self.settings.sort);
            t.reload(&ctx);
            self.tabs.push(t);
        }
        self.active = first.unwrap_or(0).min(self.tabs.len() - 1);
    }

    fn side_item_actions(&mut self, r: &egui::Response, p: &Path) {
        if r.clicked() {
            self.actions.push(Action::Open(p.to_path_buf()));
        }
        if r.middle_clicked() {
            self.actions.push(Action::OpenNewTab(p.to_path_buf()));
        }
        if let Some(paths) = r.dnd_release_payload::<crate::browser::DragFiles>() {
            let copy = r.ctx.input(|i| i.modifiers.ctrl);
            self.actions.push(Action::DropOn { target: p.to_path_buf(), paths: paths.0.clone(), copy });
        }
        let p2 = p.to_path_buf();
        r.context_menu(|ui| {
            if ui.button("Open in new tab").clicked() {
                self.actions.push(Action::OpenNewTab(p2.clone()));
                ui.close_menu();
            }
            if ui.button("What's using space here").clicked() {
                self.actions.push(Action::Analyze(p2.clone()));
                ui.close_menu();
            }
            if ui.button("Properties").clicked() {
                self.actions.push(Action::Properties(vec![p2.clone()]));
                ui.close_menu();
            }
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        let mut copied = None;
        ui.horizontal(|ui| {
            let t = &self.tabs[self.active];
            let n = t.visible.len();
            let sel = t.selection_stats();
            let mut parts = vec![format!("{n} item{}", if n == 1 { "" } else { "s" })];
            if sel.count > 0 {
                let mut s = format!("{} selected", sel.count);
                if sel.files > 0 {
                    s.push_str(&format!("  ·  {}", human_size(sel.bytes)));
                }
                parts.push(s);
            }
            if let Some(s) = &t.search {
                let done = s.done.load(std::sync::atomic::Ordering::Relaxed);
                let o = std::sync::atomic::Ordering::Relaxed;
                parts.push(if done {
                    let capped = if s.capped.load(o) { format!(" (first {})", crate::search::MAX_RESULTS) } else { String::new() };
                    format!("searched {} items in {:.2} s{capped}", s.scanned.load(o), s.took_ms.load(o) as f64 / 1000.0)
                } else {
                    format!("searching… {} looked at", s.scanned.load(o))
                });
            }
            ui.label(RichText::new(parts.join("     ")).color(th.text_weak).small());
            // A search's results, both ways (not for a plain listing).
            if let Some(s) = t.search.as_ref().filter(|s| !s.listing && s.library.is_none()) {
                if let Some(w) = crate::agentcopy::buttons(ui, th.text_faint) {
                    let shown: Vec<&Entry> = t.visible.iter().filter_map(|&i| t.entries.get(i)).collect();
                    let done = s.done.load(std::sync::atomic::Ordering::Relaxed);
                    let scope = if s.everywhere { None } else { s.origin.as_deref().or(t.loc.folder()) };
                    let c = crate::agentcopy::search_results(&s.query, scope, &shown, shown.len(), done);
                    copied = Some(crate::agentcopy::copy(ui.ctx(), &c, w));
                }
            }
            sharing::share_status(ui, &th, &mut self.share, self.settings.share_on, &mut self.actions);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                App::update_status(th, ui, &ui.ctx().clone());
                if let Some(dir) = t.loc.folder() {
                    if let Some(d) = self.drives.iter().filter(|d| dir.starts_with(&d.mount)).max_by_key(|d| d.mount.as_os_str().len()) {
                        ui.label(RichText::new(d.free_text()).color(th.text_faint).small());
                    }
                }
                for j in self.jobs.clone() {
                    let f = j.fraction();
                    let cur = j.current.lock().unwrap().clone();
                    if j.kind == OpKind::Undo {
                        // Halfway undone would be worse than done: no Cancel.
                        ui.label(RichText::new(format!("{}…", truncate(&cur, 48))).color(th.text_weak).small());
                        ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
                        continue;
                    }
                    if ui.small_button("Cancel").clicked() {
                        j.request_cancel();
                    }
                    ui.add(egui::ProgressBar::new(f).desired_width(140.0).desired_height(8.0).corner_radius(4.0));
                    ui.label(RichText::new(format!("{} {}", j.kind.verb(), truncate(&cur, 36))).color(th.text_weak).small());
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
                }
            });
        });
        if let Some(msg) = copied {
            self.toast(msg);
        }
    }

    /// Closing while files are being copied: ask first, and let the jobs
    /// clean up after themselves (a half-copied file mustn't stay behind
    /// looking finished).
    fn closing(&mut self, ctx: &egui::Context) {
        let wants = ctx.input(|i| i.viewport().close_requested());
        if wants && self.picture_holds_window() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if ctx.input(|i| i.viewport().minimized == Some(true)) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            return;
        }
        let (next, act) = close_step(self.quit, wants, !self.jobs.is_empty());
        if self.quit == Quit::Asking && next == Quit::No && !wants {
            // The work ended while the question was up, so trees stays open:
            // a later close mustn't start it again for the update.
            crate::update::dont_restart();
        }
        self.quit = next;
        match act {
            CloseAct::Nothing => {}
            CloseAct::Hold => {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                // Closed from the taskbar: bring the question into view.
                if ctx.input(|i| i.viewport().minimized == Some(true)) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            CloseAct::Close => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
        if self.quit == Quit::Stopping {
            // Also the ones that started meanwhile.
            for j in &self.jobs {
                j.request_cancel();
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let th = self.theme;
        if self.quit == Quit::Asking {
            modal(ctx, &th, "quit", |ui| {
                ui.heading("Stop and close?");
                ui.add_space(6.0);
                ui.label("trees is still working on your files. If you close now, it stops and removes the unfinished copy of the item it's on. Items already finished stay where they are.");
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.add(egui::Button::new(RichText::new("Stop and close").color(Color32::WHITE)).fill(th.danger)).clicked() {
                        self.quit = Quit::Stopping;
                    }
                    if ui.button("Keep working").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        self.quit = Quit::No;
                        crate::update::dont_restart();
                    }
                });
            });
            if self.quit == Quit::Stopping {
                self.toast("Stopping…");
                ctx.request_repaint();
            }
            return;
        }
        // A copy/move hit an existing name: ask, as Explorer does.
        if let Some(j) = self.jobs.iter().find(|j| j.pending_conflict().is_some()).cloned() {
            let (src, dst) = j.pending_conflict().unwrap();
            let for_good = j.replace_is_permanent();
            // An agent's comes up unexpected: a click meant for something
            // else mustn't land on it.
            let agent = self.agent_conflict(&j, &(src.clone(), dst.clone()), ctx.input(|i| i.focused));
            let ready = agent.as_ref().is_none_or(|a| a.1);
            if !ready {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
            modal(ctx, &th, "conflict", |ui| {
                ui.heading("Replace or skip?");
                if let Some((who, _)) = &agent {
                    ui.label(RichText::new(format!("{who} started this.")).color(th.warn));
                }
                ui.add_space(6.0);
                let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let folder = dst.parent().map(|p| p.display().to_string()).unwrap_or_default();
                ui.label(format!("The destination already has an item named \"{name}\"."));
                ui.label(RichText::new(folder).color(th.text_weak).small());
                ui.add_space(4.0);
                let info = |p: &Path| Entry::from_path(p).map(|e| format!("{} · {}", if e.is_dir { "folder".into() } else { human_size(e.size) }, entries::human_time(e.modified))).unwrap_or_default();
                ui.label(RichText::new(format!("New:       {}", info(&src))).small());
                ui.label(RichText::new(format!("Existing:  {}", info(&dst))).small());
                if for_good {
                    ui.add_space(4.0);
                    ui.label(RichText::new("The Recycle Bin can't take the existing item here. Replacing it deletes it for good, and this can't be undone.").color(th.danger));
                }
                ui.add_space(8.0);
                // Its own tick for deleting for good: never carried over from Replace.
                let all_id = egui::Id::new(("conflict-all", for_good, j.started));
                let mut all = ui.ctx().data_mut(|d| *d.get_temp_mut_or(all_id, false));
                ui.checkbox(&mut all, "Do this for all remaining conflicts");
                ui.ctx().data_mut(|d| d.insert_temp(all_id, all));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if !for_good && ui.add_enabled(ready, egui::Button::new(RichText::new("Replace").color(Color32::WHITE)).fill(th.accent)).clicked() {
                        j.answer(Conflict::Replace, all);
                    }
                    if ui.button("Keep both").clicked() {
                        j.answer(Conflict::KeepBoth, all);
                    }
                    if ui.button("Skip").clicked() {
                        j.answer(Conflict::Skip, all);
                    }
                    // Not where "Replace" was, so a double click can't hit it.
                    if for_good && ui.add_enabled(ready, egui::Button::new(RichText::new("Replace permanently").color(Color32::WHITE)).fill(th.danger)).clicked() {
                        j.answer(Conflict::ReplacePermanently, all);
                    }
                    if ui.button("Cancel").clicked() {
                        j.request_cancel();
                    }
                });
            });
        }
        if let Some(c) = &self.confirm {
            let mut close = false;
            let mut go = false;
            let (title, body) = match c {
                Confirm::DeleteForever(p) => (
                    "Delete permanently?".to_string(),
                    if p.len() == 1 {
                        format!("\"{}\" will be deleted. It won't go to the Recycle Bin, and this can't be undone.", p[0].file_name().map(|n| n.to_string_lossy()).unwrap_or_default())
                    } else {
                        format!("{} items will be deleted. They won't go to the Recycle Bin, and this can't be undone.", p.len())
                    },
                ),
                Confirm::EmptyBin => ("Empty the Recycle Bin?".to_string(), "Everything in it will be deleted for good.".to_string()),
                Confirm::Recycle(p, bytes) => (
                    "Move to the Recycle Bin?".to_string(),
                    format!(
                        "{} ({}) will go to the Recycle Bin. You can undo this, or restore it from the bin.",
                        if p.len() == 1 { format!("\"{}\"", p[0].file_name().map(|n| n.to_string_lossy()).unwrap_or_default()) } else { format!("{} items", p.len()) },
                        human_size(*bytes)
                    ),
                ),
            };
            let (go_label, go_fill) = match c {
                Confirm::Recycle(..) => ("Recycle", th.accent),
                _ => ("Delete", th.danger),
            };
            modal(ctx, &th, "confirm", |ui| {
                ui.heading(title);
                ui.add_space(6.0);
                ui.label(body);
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.add(egui::Button::new(RichText::new(go_label).color(Color32::WHITE)).fill(go_fill)).clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        close = true;
                    }
                });
            });
            if go {
                match self.confirm.take() {
                    Some(Confirm::DeleteForever(p)) => {
                        self.agent.surface.user_did("delete_forever", serde_json::Value::Null);
                        self.hover_stop_if_in(&p);
                        self.start_job(OpKind::Delete, p, None);
                    }
                    Some(Confirm::Recycle(p, _)) => {
                        self.agent.surface.user_did("recycle", serde_json::Value::Null);
                        self.apply(Action::Recycle(p), ctx);
                    }
                    Some(Confirm::EmptyBin) => {
                        self.toast("Emptying the Recycle Bin…");
                        self.space.empty_bin(ctx);
                    }
                    None => {}
                }
            } else if close {
                self.confirm = None;
            }
        }
        // Toasts, bottom center.
        if !self.toasts.is_empty() {
            let mut clicked = None;
            egui::Area::new(egui::Id::new("toasts")).anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -44.0)).order(egui::Order::Foreground).show(ctx, |ui| {
                for (i, t) in self.toasts.iter().enumerate() {
                    egui::Frame::new().fill(if th.dark { Color32::from_rgb(58, 58, 62) } else { Color32::from_rgb(40, 40, 44) }).corner_radius(10).inner_margin(egui::Margin::symmetric(14, 9)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&t.text).color(Color32::WHITE));
                            if let Some(b) = &t.button {
                                let label = if matches!(b, ToastButton::Undo(_)) { "Undo" } else { "Try again" };
                                if ui.add(egui::Button::new(RichText::new(label).color(th.accent)).frame(false)).clicked() {
                                    clicked = Some(i);
                                }
                            }
                        });
                    });
                    ui.add_space(4.0);
                }
            });
            if let Some(b) = clicked.and_then(|i| self.toasts.remove(i).button) {
                self.actions.push(Action::UndoToast(b));
            }
        }
    }
}

/// TREES_CAPTURE=<file.png>: save a picture of the window there every second
/// (for tests: the window needn't be on top, and nothing else is in it).
fn capture(ctx: &egui::Context) {
    static TO: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    let Some(to) = TO.get_or_init(|| std::env::var_os("TREES_CAPTURE").map(PathBuf::from)) else { return };
    let shot = ctx.input(|i| i.raw.events.iter().find_map(|e| match e {
        egui::Event::Screenshot { image, .. } => Some(image.clone()),
        _ => None,
    }));
    if let Some(s) = shot {
        let bytes: Vec<u8> = s.pixels.iter().flat_map(|p| p.to_array()).collect();
        let _ = image::save_buffer(to, &bytes, s.size[0] as u32, s.size[1] as u32, image::ColorType::Rgba8);
    }
    let last = egui::Id::new("capture-at");
    let now = ctx.input(|i| i.time);
    if now - ctx.data(|d| d.get_temp::<f64>(last)).unwrap_or(0.0) > 1.0 {
        ctx.data_mut(|d| d.insert_temp(last, now));
        ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
    }
    ctx.request_repaint_after(std::time::Duration::from_millis(300));
}

fn egui_extras_install(_ctx: &egui::Context) {}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// Typed letters that should jump to a name (type-ahead). A lone M is the
/// hover-mute key only while a hover preview is playing (hunt A A6: it used
/// to block every name starting with M).
pub fn type_ahead_takes(text: &str, hover_playing: bool) -> bool {
    !text.is_empty() && !text.contains(' ') && !(hover_playing && text.len() == 1 && "mM".contains(text))
}

fn ctx_copy_mcp(ctx: &egui::Context) {
    ctx.copy_text(crate::claude::mcp_add_command());
}

pub fn library_title(k: entries::Kind) -> &'static str {
    match k {
        entries::Kind::Video => "All videos",
        entries::Kind::Audio => "All music",
        entries::Kind::Image => "All pictures",
        entries::Kind::Document => "All documents",
        _ => "All files",
    }
}

/// Dragging a pinned folder (by index) in the sidebar, to reorder it or drop it on a group.
#[derive(Clone, Copy)]
struct SideDrag(usize);

fn section(ui: &mut egui::Ui, th: &Theme, title: &str) {
    ui.add_space(2.0);
    ui.label(RichText::new(title).color(th.text_faint).size(11.5).strong());
    ui.add_space(1.0);
}

fn side_item(ui: &mut egui::Ui, th: &Theme, icon: Icon, label: &str, on: bool, bar: Option<f32>) -> egui::Response {
    let h = if bar.is_some() { 40.0 } else { 28.0 };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click_and_drag());
    let drop_hover = resp.dnd_hover_payload::<crate::browser::DragFiles>().is_some() || resp.dnd_hover_payload::<SideDrag>().is_some();
    if on || resp.hovered() || drop_hover {
        ui.painter().rect_filled(rect, CornerRadius::same(7), if on || drop_hover { th.selected } else { th.hover });
    }
    let ir = egui::Rect::from_min_size(rect.min + vec2(8.0, 6.0), vec2(16.0, 16.0));
    icons::paint(ui.painter(), ir, icon, if on { th.accent } else { th.text_weak });
    // Use the whole width before cutting, and keep a drive's "(X:)" (BUGS-wed #2).
    let font = egui::FontId::proportional(13.0);
    let room = rect.width() - 32.0 - 6.0;
    let shown = ui.fonts(|f| crate::textfit::elide_keep_letter(label, room, |s| f.layout_no_wrap(s.to_string(), font.clone(), th.text).size().x));
    ui.painter().text(egui::pos2(rect.left() + 32.0, rect.top() + 14.0), egui::Align2::LEFT_CENTER, shown, font, th.text);
    if let Some(f) = bar {
        let br = egui::Rect::from_min_size(egui::pos2(rect.left() + 32.0, rect.top() + 26.0), vec2(rect.width() - 44.0, 5.0));
        ui.painter().rect_filled(br, CornerRadius::same(3), th.line);
        let col = if f > 0.9 { th.danger } else if f > 0.75 { th.warn } else { th.accent };
        ui.painter().rect_filled(egui::Rect::from_min_size(br.min, vec2(br.width() * f.clamp(0.0, 1.0), br.height())), CornerRadius::same(3), col);
    }
    resp
}

impl App {
    /// The toolbar or the status bar, at the top or the bottom.
    fn bar(&mut self, panel: &str, top: bool, ctx: &egui::Context) {
        let th = self.theme;
        let place = |id: &'static str| if top { egui::TopBottomPanel::top(id) } else { egui::TopBottomPanel::bottom(id) };
        if panel == "toolbar" {
            place("toolbar").frame(egui::Frame::new().fill(th.bg).inner_margin(egui::Margin::symmetric(8, 7))).show(ctx, |ui| self.toolbar(ui, ctx));
        } else {
            place("status").frame(egui::Frame::new().fill(th.bg).inner_margin(egui::Margin::symmetric(12, 4)).stroke(Stroke::new(1.0_f32, th.line))).show(ctx, |ui| self.status_bar(ui));
        }
    }

    /// The places or the preview pane, left or right. True if it's the pane
    /// and it shows.
    fn side_panel(&mut self, panel: &str, left: bool, resized: bool, ctx: &egui::Context) -> bool {
        let th = self.theme;
        // In a small window the side panels give way to the file list (hunt
        // A A8); a width squeezed that way isn't saved, so it comes back.
        let screen_w = ctx.screen_rect().width();
        let places = panel == "places";
        if !places && self.tab_ref().view != TabView::Files {
            return false;
        }
        let (min, max, full, saved) = if places {
            (150.0, (screen_w * 0.24).clamp(150.0, 360.0), 360.0, self.settings.sidebar_width)
        } else {
            (240.0, (screen_w * 0.32).clamp(240.0, 640.0), 640.0, self.settings.pane_width)
        };
        // An id per side: egui remembers where a panel was by its id.
        let id = egui::Id::new((if places { "sidebar" } else { "pane" }, left));
        if resized {
            // Forget the remembered width, so the new one is taken.
            ctx.data_mut(|d| d.remove::<egui::containers::panel::PanelState>(id));
        }
        let side = if left { egui::SidePanel::left(id) } else { egui::SidePanel::right(id) };
        let frame = if places { egui::Frame::new().fill(th.sidebar).inner_margin(egui::Margin::symmetric(8, 4)) } else { egui::Frame::new().fill(th.panel).inner_margin(egui::Margin::same(14)) };
        let r = side.resizable(true).default_width(saved).width_range(min..=max).frame(frame).show(ctx, |ui| {
            self.panel_grip(ui, panel);
            if places {
                self.sidebar(ui);
            } else {
                self.preview_pane(ui, ctx);
            }
        });
        let w = r.response.rect.width();
        let squeezed = max < full && w >= max - 1.0 && saved > w;
        if (w - saved).abs() > 1.0 && !squeezed && !resized {
            if places {
                self.settings.sidebar_width = w;
            } else {
                self.settings.pane_width = w;
            }
            self.save_soon();
        }
        !places
    }
}

impl App {
    /// The tabs, the bars, the panels and the files.
    fn main_view(&mut self, ctx: &egui::Context) {
        let th = self.theme;
        egui::TopBottomPanel::top("menubar").frame(egui::Frame::new().fill(th.sidebar).inner_margin(egui::Margin { left: 6, right: 6, top: 2, bottom: 0 })).show(ctx, |ui| {
            self.menu_bar(ui, ctx);
        });
        egui::TopBottomPanel::top("tabs").frame(egui::Frame::new().fill(th.sidebar).inner_margin(egui::Margin { left: 8, right: 8, top: 6, bottom: 0 })).show(ctx, |ui| {
            self.tab_strip(ui, ctx);
        });
        for p in self.panels_at("top") {
            self.bar(&p, true, ctx);
        }
        self.egg_banner(ctx);
        for p in self.panels_at("bottom") {
            self.bar(&p, false, ctx);
        }
        let resized = std::mem::take(&mut self.agent.resized);
        let mut pane_shown = false;
        for (region, left) in [("left", true), ("right", false)] {
            for p in self.panels_at(region) {
                pane_shown |= self.side_panel(&p, left, resized, ctx);
            }
        }
        if !pane_shown {
            if let Some(p) = &mut self.pane_player {
                p.stop();
            }
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(th.bg).inner_margin(egui::Margin { left: 10, right: 4, top: 4, bottom: 0 })).show(ctx, |ui| {
            match self.tab_ref().view {
                TabView::Files => self.files_view(ui, ctx),
                TabView::Space => self.space_view(ui, ctx),
                TabView::TreeMap => self.tree_map_view(ui, ctx),
            }
        });
        self.folder_peek(ctx);
        self.decks_window(ctx);
        self.estimate_window(ctx);
        self.info_card(ctx);
        self.fallback_menu(ctx);
        self.menu_prefs_window(ctx);
        self.tag_picker(ctx);
    }
}

pub fn modal(ctx: &egui::Context, th: &Theme, id: &str, add: impl FnOnce(&mut egui::Ui)) {
    // Dim everything behind.
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new((id, "dim"))).order(egui::Order::Middle).fixed_pos(screen.min).show(ctx, |ui| {
        let (r, _) = ui.allocate_exact_size(screen.size(), Sense::click());
        ui.painter().rect_filled(r, CornerRadius::ZERO, Color32::from_black_alpha(90));
    });
    egui::Window::new(id)
        .title_bar(false)
        .resizable(false)
        .collapsible(false)
        .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, -40.0))
        .order(egui::Order::Foreground)
        .frame(egui::Frame::window(&ctx.style()).inner_margin(20).fill(th.card))
        .show(ctx, |ui| {
            ui.set_max_width(440.0);
            add(ui);
        });
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // The watchdog notes a frame that runs past 5 s (crashlog.rs).
        let _frame = crate::crashlog::Frame::begin();
        self.now = ctx.input(|i| i.time);
        if self.now - self.crash_state_at > 0.5 {
            self.crash_state_at = self.now;
            crate::crashlog::set_state(self.crash_state());
        }
        if self.hwnd == 0 {
            self.hwnd = App::hwnd_from(frame);
        }
        // A native context menu runs its own modal loop. It opens at the
        // start of a frame once the frames showing the new selection are on
        // screen, and the window repaints as soon as it closes so selection,
        // side panel, status and whatever was picked show without waiting for
        // the mouse to move.
        let (run, left) = menu_step(self.menu_pending.take());
        self.menu_pending = left;
        if let Some(a) = run {
            self.apply(a, ctx);
            ctx.request_repaint();
        } else if self.menu_pending.is_some() {
            ctx.request_repaint();
        }
        self.feedback.load();
        self.poll(ctx);
        self.closing(ctx);
        // A question or a menu that's up when the frame starts has the keys:
        // Enter mustn't also open the files behind it, nor Esc drop a search.
        let own = self.confirm.is_some() || self.fallback.is_some() || self.quit == Quit::Asking || self.jobs.iter().any(|j| j.pending_conflict().is_some()) || crate::share::pairing().is_some() || crate::share::first_offer().is_some();
        let asking = own || self.agent.asking();
        self.share_tick(ctx);
        self.agent_tick(ctx);
        self.players(frame);
        let th = self.theme;

        let picture = self.picture.is_some();
        if picture {
            self.picture_view(ctx, asking, own);
        } else {
            self.main_view(ctx);
        }
        self.dialogs(ctx);
        self.help_windows(ctx);
        self.share_windows(ctx);
        self.agent_window(ctx);
        capture(ctx);
        // One question at a time: trees' own come first.
        if !self.picture_asks() && self.confirm.is_none() && self.quit != Quit::Asking && !self.jobs.iter().any(|j| j.pending_conflict().is_some()) && crate::share::pairing().is_none() && crate::share::first_offer().is_none() {
            self.agent_question(ctx);
        } else {
            self.agent_question_hidden();
        }
        let about = format!(
            "trees {} on {} {}; video previews {}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            if self.hover.is_some() { "on" } else { "off (libmpv missing)" }
        );
        let location = self.tab_ref().loc.folder().map(|p| p.display().to_string()).unwrap_or_default();
        match self.feedback.show(ctx, &th, &about, &location, self.now) {
            Some(crate::feedback::Out::Reveal(p)) => {
                if shell::reveal_in_system(&p).is_err() {
                    let _ = shell::open(p.parent().unwrap_or(&p));
                }
            }
            Some(crate::feedback::Out::Url(u)) => {
                if let Err(e) = shell::open(Path::new(&u)) {
                    self.toast(format!("{e:#}"));
                }
            }
            None => {}
        }
        self.feedback.tick(self.now);
        if !asking && !picture && self.picture.is_none() {
            self.keyboard(ctx);
        }
        self.settle_hover(ctx);
        // Files dropped onto the window from other apps: copy them here.
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        // Files dragged out and let go back over trees: that's a cancelled
        // drag, not a request to copy them next to themselves.
        let own = self.dragged_out.as_ref().is_some_and(|(out, at)| at.elapsed().as_secs_f32() < 3.0 && dropped.iter().all(|p| out.contains(p)));
        if !dropped.is_empty() && !own && !picture {
            if let Some(dir) = self.target_dir() {
                self.start_job(OpKind::Copy, dropped, Some(dir));
            }
        }
        for a in std::mem::take(&mut self.actions) {
            if is_native_menu(&a) {
                // Not now: see menu_step.
                self.menu_pending = Some((a, MENU_WAIT_FRAMES));
                ctx.request_repaint();
                continue;
            }
            let name = agent::log_name(&a);
            self.apply(a, ctx);
            // Not yet when it asks first: that's logged at the yes.
            if let Some(n) = name.filter(|_| self.confirm.is_none()) {
                self.agent.surface.user_did(n, serde_json::Value::Null);
            }
        }
        self.folders.end_frame();
        // From the moment the mouse rests on a video, so the rate doesn't change when it starts.
        let video = (self.hover.is_some() && self.hover_target.is_some()) || self.pane_player.as_ref().is_some_and(|p| p.path.is_some() && !p.paused);
        crate::surface::end_frame(frame.gl().map(|g| &**g), video);
    }

    /// After a drag out to another app, Windows' drag loop swallowed the
    /// mouse-up, so egui would think the button is still held (the next click
    /// would start a drag). Hand it the release before anything else.
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        if std::mem::take(&mut self.drag_release) {
            let pos = raw.events.iter().find_map(|e| if let egui::Event::PointerMoved(p) = e { Some(*p) } else { None }).unwrap_or(egui::Pos2::ZERO);
            raw.events.insert(0, egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: raw.modifiers });
            // Then where the pointer is now (outside, usually); later moves in this batch put it back.
            raw.events.insert(1, egui::Event::PointerGone);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.finish_follows();
        if !self.settings.keep_saved_tabs {
            self.settings.pinned_tabs = self.tabs[..self.tab_pins.min(self.tabs.len())].iter().filter_map(|t| t.loc.saved()).collect();
        }
        self.settings.tabs = self.settings.tabs_on_exit(self.tabs.iter().filter_map(|t| t.loc.saved()).collect());
        self.save_layout_now();
        self.settings.save();
        self.feedback.save();
        crate::share::shutdown();
        self.agent.layout.finish();
        crate::saver::finish();
        // A ready update installs now (a helper waits for trees to exit).
        crate::update::on_exit(self.settings.auto_update);
        // Players' GL objects go with the context; drop mpv cleanly.
        if let Some(p) = &mut self.hover {
            p.stop();
        }
        if let Some(p) = &mut self.pane_player {
            p.stop();
        }
    }
}

/// Where closing the window stands while file jobs run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Quit {
    #[default]
    No,
    /// The question is up.
    Asking,
    /// "Stop and close": the jobs are winding down.
    Stopping,
}

#[derive(Debug, PartialEq, Eq)]
enum CloseAct {
    Nothing,
    /// Don't close yet.
    Hold,
    Close,
}

fn close_step(q: Quit, wants: bool, working: bool) -> (Quit, CloseAct) {
    match (q, wants, working) {
        // Nothing (left) to wait for.
        (_, true, false) => (Quit::No, CloseAct::Nothing),
        (Quit::Stopping, false, false) => (Quit::No, CloseAct::Close),
        (Quit::Asking, false, false) => (Quit::No, CloseAct::Nothing),
        // Closed again while a stuck job (a dead share) winds down: let go.
        (Quit::Stopping, true, true) => (Quit::No, CloseAct::Nothing),
        (_, true, true) => (Quit::Asking, CloseAct::Hold),
        (q, false, _) => (q, CloseAct::Nothing),
    }
}

/// A drive or a shared folder (`\\server\share`): there's nothing else it could be.
fn folder_by_itself(p: &Path) -> bool {
    p.has_root() && p.parent().is_none()
}

/// Whether `p` is a folder, if it's on screen or saved as one. None: ask the
/// disk. A search lists a link to a folder as a link, so that one is asked about.
fn known_folder<'a>(p: &Path, mut saved: impl Iterator<Item = &'a PathBuf>, entries: &[Entry]) -> Option<bool> {
    if let Some(e) = entries.iter().find(|e| e.path == p).filter(|e| e.is_dir || !e.is_link) {
        return Some(e.is_dir);
    }
    (folder_by_itself(p) || saved.any(|f| f == p)).then_some(true)
}

/// See `App::only_folders`. `ask` gets everything that isn't known, once.
fn only_folders(paths: &[PathBuf], known: impl Fn(&Path) -> Option<bool>, ask: impl FnOnce(&[PathBuf]) -> Vec<Option<crate::dircache::Seen>>) -> Vec<PathBuf> {
    let unknown: Vec<PathBuf> = paths.iter().filter(|p| known(p).is_none()).cloned().collect();
    let seen = if unknown.is_empty() { Vec::new() } else { ask(&unknown) };
    let mut seen = seen.into_iter();
    paths.iter().filter(|p| known(p).unwrap_or_else(|| crate::dircache::as_folder(p, seen.next().flatten()))).cloned().collect()
}

#[cfg(test)]
mod close_tests {
    /// None of these are there, so the disk would say no.
    #[cfg(windows)]
    #[test]
    fn folders_are_known_without_asking_the_disk() {
        for (p, yes) in [(r"Q:\", true), (r"\\nobody\share", true), (r"\\nobody\share\", true), (r"\\nobody\share\a", false), (r"Q:\a", false), ("Q:", false), ("", false)] {
            assert_eq!(super::folder_by_itself(Path::new(p)), yes, "{p}");
        }
        let d = std::env::temp_dir().join(format!("trees-known-{}", std::process::id()));
        std::fs::create_dir_all(d.join("dir")).unwrap();
        std::fs::create_dir_all(d.join("link")).unwrap();
        std::fs::write(d.join("file"), "x").unwrap();
        let mut l = crate::entries::list_dir(&d).unwrap();
        let link = l.iter_mut().find(|e| e.name == "link").unwrap();
        (link.is_link, link.is_dir) = (true, false);
        std::fs::remove_dir_all(&d).unwrap();
        let saved = [d.join("pinned")];
        let known = |p: &Path| super::known_folder(p, saved.iter(), &l);
        for p in [d.join("dir"), d.join("pinned"), r"Q:\".into(), r"\\nobody\share".into()] {
            assert_eq!(known(&p), Some(true), "{}", p.display());
        }
        assert_eq!(known(&d.join("file")), Some(false));
        assert!(known(&d.join("link")).is_none() && known(&d.join("new")).is_none());
        // Dropped together: one question for all that aren't known, in order.
        use crate::dircache::Seen;
        let asked = std::cell::RefCell::new(Vec::new());
        let ask = |p: &[PathBuf]| { asked.borrow_mut().push(p.to_vec()); vec![Some(Seen::File), Some(Seen::Folder), None] };
        let all: Vec<PathBuf> = ["new", "dir", "link", "file", "off"].iter().map(|n| d.join(n)).collect();
        assert_eq!(super::only_folders(&all, known, ask), [d.join("dir"), d.join("link"), d.join("off")]);
        assert_eq!(*asked.borrow(), [vec![d.join("new"), d.join("link"), d.join("off")]]);
        assert_eq!(super::only_folders(&all[1..2], known, |_| panic!("the disk was asked")), [d.join("dir")]);
    }

    /// A question to a disk or another computer can take 20 s and more, and
    /// the window stands still meanwhile. They go through `dircache`, or run on
    /// a thread and say so.
    #[test]
    fn the_window_never_asks_a_disk_directly() {
        for (name, code) in [
            ("main.rs", include_str!("main.rs")),
            ("app.rs", include_str!("app.rs")),
            ("browser.rs", include_str!("browser.rs")),
            ("tab.rs", include_str!("tab.rs")),
            ("app/folders.rs", include_str!("app/folders.rs")),
            ("app/shelves.rs", include_str!("app/shelves.rs")),
        ] {
            let code = code.replace("\r\n", "\n");
            let code = code.split("#[cfg(test)]\nmod ").next().unwrap();
            for (i, line) in code.lines().enumerate().filter(|(_, l)| !l.trim_start().starts_with("//")) {
                let asks = [".is_dir()", ".is_file()", ".exists()", "metadata(", "canonicalize(", "read_dir(", "read_link(", "File::open(", "OpenOptions", "fs::read", "fs::write("].iter().any(|q| line.contains(q));
                assert!(!asks || line.contains("m.is_dir()") || line.contains("// on a thread"), "{name}:{}: {}", i + 1, line.trim());
            }
        }
    }

    use super::*;

    #[test]
    fn a_toast_undoes_its_own_change() {
        let mut u = Undos::default();
        let a = u.push(Undo::Created("a".into()));
        let b = u.push(Undo::Created("b".into()));
        assert_eq!(u.take(Some(a)).unwrap().label(), "Undo new a");
        assert!(!u.has(a) && u.has(b));
        assert!(u.take(Some(a)).is_none(), "only once");
        assert_eq!(u.take(None).unwrap().label(), "Undo new b");
        assert!(u.take(None).is_none() && u.last().is_none());
        let c = u.push(Undo::Created("c".into()));
        assert!(c > b, "numbers aren't used twice");
        let again = u.push(Undo::Recycled(vec!["c".into()]));
        assert!(u.covered(c) && !u.covered(again));
        u.take(None);
        assert!(!u.covered(c), "its turn once the later one is undone");
    }

    #[test]
    fn closing_waits_for_file_jobs() {
        use CloseAct::*;
        assert_eq!(close_step(Quit::No, true, false), (Quit::No, Nothing), "idle: just closes");
        assert_eq!(close_step(Quit::No, true, true), (Quit::Asking, Hold));
        assert_eq!(close_step(Quit::Asking, false, true), (Quit::Asking, Nothing));
        assert_eq!(close_step(Quit::Asking, false, false), (Quit::No, Nothing), "finished while asking: stays open");
        assert_eq!(close_step(Quit::Stopping, false, true), (Quit::Stopping, Nothing));
        assert_eq!(close_step(Quit::Stopping, true, true), (Quit::No, Nothing), "closing again insists");
        assert_eq!(close_step(Quit::Stopping, false, false), (Quit::No, Close));
        assert_eq!(close_step(Quit::No, false, true), (Quit::No, Nothing));
    }
}

#[cfg(test)]
mod menu_wait_tests {
    use super::*;

    #[test]
    fn native_menus_wait_other_actions_do_not() {
        assert!(is_native_menu(&Action::NativeMenu { extended: false, ours: true }));
        assert!(is_native_menu(&Action::BackgroundNative { extended: true }));
        assert!(!is_native_menu(&Action::Open(PathBuf::from("a"))));
        // trees' own menu is drawn by egui: no wait, no modal loop.
        assert!(!is_native_menu(&Action::ContextMenu { extended: false }));
        assert!(!is_native_menu(&Action::BackgroundMenu { extended: false }));
        assert!(!is_native_menu(&Action::DragOut(vec![PathBuf::from("a")])));
    }

    #[test]
    fn right_click_opens_trees_menu_unless_asked_for_windows() {
        // BUGS-wed #6: trees' own (themed) menu is the default.
        assert!(!right_click_opens_native(false, false));
        // Alt+right-click: the Windows menu with its extended verbs.
        assert!(right_click_opens_native(false, true));
        // The setting brings back the 0.4.0 behaviour.
        assert!(right_click_opens_native(true, false));
    }

    #[test]
    fn menu_opens_after_the_wait_frames() {
        // Queued at the end of the right-click frame.
        let mut pending = Some(("menu", MENU_WAIT_FRAMES));
        let mut frames = 0;
        loop {
            let (run, left) = menu_step(pending.take());
            pending = left;
            if let Some(a) = run {
                assert_eq!(a, "menu");
                break;
            }
            frames += 1;
            assert!(frames < 10, "menu never opened");
        }
        assert_eq!(frames, MENU_WAIT_FRAMES as usize);
        assert!(MENU_WAIT_FRAMES >= 1, "the new selection must be painted before the menu opens");
        assert_eq!(menu_step::<&str>(None), (None, None));
    }
}
