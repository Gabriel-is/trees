//! Folders that say something: faces on folder tiles (Shift+wheel or
//! Shift+click flips them), the hover peek, the extra details columns, the
//! folder insights in the right pane, and the face deck editor.
//! The data comes from `folderinfo` (lazy, budgeted walks plus the saved
//! space scan); decks and painting from `faces`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use eframe::egui::{self, pos2, vec2, Align2, CornerRadius, FontId, Rect, RichText, Sense};

use super::*;
use crate::agentcopy::{self, AgentCopy};
use crate::faces::{self, Face, FaceCtx, Reach};
use crate::folderinfo::{self, ScanFacts, Summary};
use crate::settings::ExtraCol;
use crate::space::view::SpaceState;

/// Folder state that lives for the session (not saved).
#[derive(Default)]
pub struct FolderUi {
    /// The face each folder shows: an index into its deck.
    pub pick: HashMap<PathBuf, usize>,
    /// Shift+wheel collected over a folder until it adds up to a notch.
    pub wheel: f32,
    /// The folder the mouse rests on (this frame), and since when.
    pub peek_want: Option<(PathBuf, Option<SystemTime>, egui::Pos2)>,
    pub peek: Option<(PathBuf, f64)>,
    /// A face Shift+click just stepped: don't select on that click.
    pub eat_click: bool,
    /// The deck editor window.
    pub decks_open: bool,
    /// The current folder's modified time, looked up at most every 2 s.
    pub cur_mtime: Option<(PathBuf, Option<SystemTime>, f64)>,
    /// That look, under way on a thread: a drive that's asleep takes long.
    pub cur_mtime_rx: Option<(PathBuf, std::sync::mpsc::Receiver<Option<SystemTime>>)>,
    /// Fingerprint of the last extra-column sort: (visible hash, arrivals).
    pub sorted: (u64, u64),
}

/// Exact totals for `p` from any space scan this session that covers it.
pub fn scan_facts(space: &SpaceState, p: &Path) -> Option<ScanFacts> {
    for r in space.result.iter().chain(space.cache.values()) {
        let Ok(rel) = p.strip_prefix(&r.root) else { continue };
        let names: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
        if let Some(n) = r.tree.at(&names).filter(|n| n.is_dir && !n.denied) {
            return Some(ScanFacts::from_node(p, n));
        }
    }
    None
}

impl App {
    /// A folder's summary (asked for again: call each frame it's on screen).
    pub fn summary(&mut self, path: &Path, mtime: Option<SystemTime>) -> Option<Arc<Summary>> {
        self.folders.get(path, mtime)
    }

    /// The current folder's modified time as last looked up (a look every
    /// 2 s, never waited for). None: not known yet.
    fn current_mtime(&mut self, dir: &Path) -> Option<Option<SystemTime>> {
        let now = self.now;
        if let Some((p, rx)) = &self.fui.cur_mtime_rx {
            match rx.try_recv() {
                Ok(m) => {
                    self.fui.cur_mtime = Some((p.clone(), m, now));
                    self.fui.cur_mtime_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.fui.cur_mtime_rx = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let known = self.fui.cur_mtime.as_ref().filter(|c| c.0 == dir).map(|c| (c.1, c.2));
        let asked = self.fui.cur_mtime_rx.as_ref().is_some_and(|(p, _)| p == dir);
        if !asked && known.is_none_or(|(_, at)| now - at >= 2.0) {
            let (tx, rx) = std::sync::mpsc::channel();
            let (d, wake) = (dir.to_path_buf(), self.repaint.clone());
            std::thread::spawn(move || {
                let _ = tx.send(std::fs::metadata(d).and_then(|m| m.modified()).ok()); // on a thread
                wake.request_repaint();
            });
            self.fui.cur_mtime_rx = Some((dir.to_path_buf(), rx));
        }
        known.map(|k| k.0)
    }

    /// The current folder's summary.
    pub fn current_summary(&mut self) -> Option<(PathBuf, Arc<Summary>)> {
        let dir = self.tab_ref().loc.folder()?.to_path_buf();
        if self.tab_ref().search.is_some() {
            return None;
        }
        let m = self.current_mtime(&dir)?;
        self.summary(&dir, m).map(|s| (dir, s))
    }

    /// The deck for a folder, and the face showing now.
    fn deck_and_face(&self, path: &Path, s: &Summary) -> (Vec<Face>, usize) {
        let deck = self.settings.face_decks.deck_for(path, s.kind);
        let cur = self.fui.pick.get(path).copied().unwrap_or(0) % deck.len().max(1);
        (deck, cur)
    }

    fn step_face(&mut self, path: &Path, delta: i32) {
        let Some(s) = self.folders.peek(path) else { return };
        let (deck, cur) = self.deck_and_face(path, &s);
        self.fui.pick.insert(path.to_path_buf(), faces::step(cur, delta, deck.len()));
    }

    /// Shift+wheel and Shift+click on a folder's face flip through its deck.
    pub fn face_input(&mut self, ctx: &egui::Context, tr: Rect, e: &Entry, resp: &egui::Response) {
        if !resp.hovered() || self.folders.peek(&e.path).is_none() {
            return;
        }
        let (shift, d) = ctx.input(|i| (i.modifiers.shift, i.raw_scroll_delta.y + i.raw_scroll_delta.x));
        if shift && d != 0.0 {
            self.fui.wheel += d;
            // A mouse notch is ~50 points; touchpads send many small ones.
            while self.fui.wheel.abs() >= 40.0 {
                let dir = if self.fui.wheel > 0.0 { -1 } else { 1 };
                self.step_face(&e.path, dir);
                self.fui.wheel -= 40.0 * self.fui.wheel.signum();
            }
        }
        let (m, at) = ctx.input(|i| (i.modifiers, i.pointer.interact_pos()));
        if resp.clicked() && m.shift && !m.command && at.is_some_and(|c| tr.contains(c)) {
            self.step_face(&e.path, 1);
            self.fui.eat_click = true;
        }
    }

    /// Draw a folder tile's face into `tr`. The plain folder shows while
    /// it's being counted.
    pub fn folder_face(&mut self, ui: &egui::Ui, tr: Rect, e: &Entry, hovered: bool, parent_bytes: Option<u64>) {
        let th = self.theme;
        let p = ui.painter_at(tr.expand(4.0));
        let Some(s) = self.summary(&e.path, e.modified) else {
            let sz = tr.height().min(tr.width()) * 0.78;
            icons::folder(&p, Rect::from_center_size(tr.center(), vec2(sz * 1.15, sz)), th.folder);
            return;
        };
        let (deck, cur) = self.deck_and_face(&e.path, &s);
        let face = deck.get(cur).copied().unwrap_or(Face::Heavy);
        let private = e.hidden || faces::is_private(&e.path);
        let mut thumbs = Vec::new();
        if face == Face::Peek && !private {
            for m in &s.media {
                let name = m.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let ext = entries::ext_of(&name);
                let kind = entries::kind_of(&ext, false);
                if let Some(t) = self.thumbs.get(m, None, kind, &ext, false) {
                    thumbs.push((t.id(), t.size_vec2()));
                }
            }
        }
        // Keep a folder's proportions: not wider than 1.5 : 1.
        let w = tr.width().min(tr.height() * 1.5);
        let fr = Rect::from_center_size(tr.center(), vec2(w, tr.height()));
        let cx = FaceCtx { th: &th, summary: &s, parent_bytes, thumbs, private, now: folderinfo::now_secs() };
        faces::paint_face(&p, fr, face, &cx);
        if hovered {
            faces::deck_dots(&p, pos2(fr.center().x, fr.bottom() + 2.0), deck.len(), cur, &th);
        }
    }

    /// Note the folder under the mouse; the peek shows after a short rest.
    pub fn want_peek(&mut self, e: &Entry, at: egui::Pos2) {
        self.fui.peek_want = Some((e.path.clone(), e.modified, at));
    }

    /// The hover peek: a folder's summary and its first few items.
    pub fn folder_peek(&mut self, ctx: &egui::Context) {
        let Some((path, mtime, at)) = self.fui.peek_want.take() else {
            self.fui.peek = None;
            return;
        };
        let now = self.now;
        match &self.fui.peek {
            Some((p, _)) if *p == path => {}
            _ => self.fui.peek = Some((path.clone(), now)),
        }
        let since = self.fui.peek.as_ref().map(|p| p.1).unwrap_or(now);
        if now - since < 0.5 {
            ctx.request_repaint_after(std::time::Duration::from_millis(520));
            return;
        }
        // Not while dragging, or with a menu up.
        if egui::DragAndDrop::has_any_payload(ctx) || ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        let th = self.theme;
        let s = self.summary(&path, mtime);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
        let w = 280.0;
        let screen = ctx.screen_rect();
        let mut pos = at + vec2(16.0, 18.0);
        if pos.x + w + 12.0 > screen.right() {
            pos.x = (at.x - w - 16.0).max(screen.left() + 4.0);
        }
        if pos.y + 260.0 > screen.bottom() {
            pos.y = (at.y - 270.0).max(screen.top() + 4.0);
        }
        egui::Area::new(egui::Id::new("folder-peek")).order(egui::Order::Tooltip).fixed_pos(pos).interactable(false).show(ctx, |ui| {
            egui::Frame::popup(&ctx.style()).fill(th.card).corner_radius(10).inner_margin(12).show(ui, |ui| {
                ui.set_width(w);
                ui.label(RichText::new(truncate(&name, 40)).strong().color(th.text));
                let Some(s) = s else {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Counting…").color(th.text_weak).small());
                    });
                    return;
                };
                let kind = match &s.git {
                    Some(b) => format!("Git repo on {b}"),
                    None => s.kind.label().to_string(),
                };
                ui.label(RichText::new(format!("{kind}  ·  {}  ·  {}", s.size_label(), s.files_label())).color(th.text_weak).small());
                ui.add_space(6.0);
                let (r, _) = ui.allocate_exact_size(vec2(w, 6.0), Sense::hover());
                faces::type_strip(ui.painter(), r, &s, true, &th);
                ui.add_space(6.0);
                for (n, dir) in &s.first {
                    ui.horizontal(|ui| {
                        let (ir, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                        if *dir {
                            icons::folder(ui.painter(), ir, th.folder);
                        } else {
                            let ext = entries::ext_of(n);
                            icons::file(ui.painter(), ir, entries::kind_of(&ext, false), "", th.dark);
                        }
                        ui.label(RichText::new(truncate(n, 40)).color(th.text).small());
                    });
                }
                let more = s.items().saturating_sub(s.first.len() as u64);
                if more > 0 {
                    ui.label(RichText::new(format!("and {} more", folderinfo::group(more))).color(th.text_faint).small());
                }
                if s.newest > 0 {
                    ui.label(RichText::new(format!("Last change {}", folderinfo::ago(s.newest, folderinfo::now_secs()))).color(th.text_faint).small());
                }
            });
        });
    }

    // ------------------------------------------------------------ details columns

    /// The extra (folder) columns that show, in their order.
    pub fn extra_cols(&self) -> Vec<ExtraCol> {
        self.settings.details_columns.iter().filter_map(|s| s.col.extra()).collect()
    }

    /// Header right-click (and View → Details columns): every column,
    /// ticked when it shows, plus folder sizes and a reset.
    pub fn extra_cols_menu(&mut self, ui: &mut egui::Ui) {
        use crate::columns::{self, Col};
        if self.settings.details_columns.is_empty() {
            self.settings.fix_columns();
        }
        ui.set_min_width(240.0);
        ui.label(RichText::new("Columns").strong());
        for c in Col::ALL {
            let mut on = columns::shows(&self.settings.details_columns, c);
            let label = if c.extra().is_some() { format!("{} (folders)", c.label()) } else { c.label().to_string() };
            let r = ui.add_enabled(c != Col::Name, egui::Checkbox::new(&mut on, label));
            if r.changed() {
                columns::toggle(&mut self.settings.details_columns, c);
                if !on && c.extra().is_some() && self.settings.extra_sort.is_some_and(|(k, _)| Some(k) == c.extra()) {
                    self.settings.extra_sort = None;
                }
                self.settings.sync_extra_from_columns();
                self.save_soon();
            }
        }
        ui.separator();
        let mut fs = self.settings.details_extra.contains(&ExtraCol::FolderSize);
        if crate::theme::tick_box(ui, &mut fs, "Folder sizes in the Size column").changed() {
            if fs {
                self.settings.details_extra.insert(0, ExtraCol::FolderSize);
            } else {
                self.settings.details_extra.retain(|x| *x != ExtraCol::FolderSize);
                if self.settings.extra_sort.is_some_and(|(k, _)| k == ExtraCol::FolderSize) {
                    self.settings.extra_sort = None;
                }
            }
            self.save_soon();
        }
        if ui.button("Reset columns").clicked() {
            self.settings.details_columns = columns::defaults();
            self.settings.sync_extra_from_columns();
            self.save_soon();
            ui.close_menu();
        }
        ui.label(RichText::new("Drag a header to move it. Drag its edge to resize; double-click the edge to fit.").color(self.theme.text_faint).small());
    }

    /// An extra column's text for a row (None: Type mix, which is drawn).
    pub fn extra_text(&mut self, e: &Entry, c: ExtraCol) -> Option<String> {
        if !e.is_dir {
            return (c == ExtraCol::Newest).then(|| entries::human_time(e.modified));
        }
        let Some(s) = self.folders.get(&e.path, e.modified) else { return Some("…".into()) };
        let plus = if s.partial && !s.from_scan { "+" } else { "" };
        match c {
            ExtraCol::Items => Some(format!("{}", folderinfo::group(s.items()))),
            ExtraCol::Subfolders => Some(format!("{}", folderinfo::group(s.direct_dirs))),
            ExtraCol::Newest if s.newest > 0 => {
                let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(s.newest as u64);
                Some(format!("{}{plus}", entries::human_time(Some(t))))
            }
            ExtraCol::Newest => Some(String::new()),
            ExtraCol::TypeMix => None,
            ExtraCol::FolderSize => Some(s.size_label()),
        }
    }

    /// Click on an extra column's header: sort by it (again: flip).
    pub fn set_extra_sort(&mut self, c: ExtraCol) {
        self.settings.extra_sort = match self.settings.extra_sort {
            Some((k, d)) if k == c => Some((c, !d)),
            // Sizes, counts and dates read best biggest/newest first.
            _ => Some((c, c != ExtraCol::TypeMix)),
        };
        self.fui.sorted = (0, 0);
        self.save_soon();
    }

    /// Keep the details list ordered by an extra column while summaries
    /// arrive. Reorders `visible` (so selection and keys keep working) only
    /// when something changed.
    pub fn apply_extra_sort(&mut self) {
        let Some((col, desc)) = self.settings.extra_sort else { return };
        if self.settings.view != ViewMode::Details {
            return;
        }
        let folders_first = self.settings.sort.folders_first;
        let t = &mut self.tabs[self.active];
        extra_sort_pass(&mut self.folders, t, col, desc, folders_first, &mut self.fui.sorted);
    }

    /// Paint one extra column's cell for a row.
    pub fn extra_cell(&mut self, p: &egui::Painter, r: Rect, e: &Entry, c: ExtraCol) {
        let th = self.theme;
        if !e.is_dir {
            if c == ExtraCol::Newest {
                p.text(pos2(r.left() + 8.0, r.center().y), Align2::LEFT_CENTER, entries::human_time(e.modified), FontId::proportional(12.5), th.text_faint);
            }
            return;
        }
        let Some(s) = self.folders.get(&e.path, e.modified) else {
            p.text(pos2(r.left() + 8.0, r.center().y), Align2::LEFT_CENTER, "…", FontId::proportional(12.5), th.text_faint);
            return;
        };
        let plus = if s.partial && !s.from_scan { "+" } else { "" };
        let txt = match c {
            ExtraCol::Items => format!("{}", folderinfo::group(s.items())),
            ExtraCol::Subfolders => format!("{}", folderinfo::group(s.direct_dirs)),
            ExtraCol::Newest => {
                if s.newest > 0 {
                    let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(s.newest as u64);
                    format!("{}{plus}", entries::human_time(Some(t)))
                } else {
                    String::new()
                }
            }
            ExtraCol::TypeMix => {
                let strip = Rect::from_min_size(pos2(r.left() + 8.0, r.center().y - 4.0), vec2(r.width() - 16.0, 8.0));
                faces::type_strip(p, strip, &s, true, &th);
                return;
            }
            ExtraCol::FolderSize => s.size_label(),
        };
        let right = matches!(c, ExtraCol::Items | ExtraCol::Subfolders);
        if right {
            p.text(pos2(r.right() - 10.0, r.center().y), Align2::RIGHT_CENTER, txt, FontId::proportional(12.5), th.text_weak);
        } else {
            p.text(pos2(r.left() + 8.0, r.center().y), Align2::LEFT_CENTER, txt, FontId::proportional(12.5), th.text_weak);
        }
    }

    // ------------------------------------------------------------ insights panel

    /// The right pane for search results with nothing selected.
    fn search_insights(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        let t = self.tab_ref();
        let Some(s) = t.search.as_ref() else { return };
        let done = s.done.load(std::sync::atomic::Ordering::Relaxed);
        let title = match s.library {
            Some(k) => crate::app::library_title(k).to_string(),
            None => format!("Results for \"{}\"", s.query),
        };
        let (files, folders, bytes) = search_totals(t.visible.iter().filter_map(|&i| t.entries.get(i)));
        ui.add_space(20.0);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(truncate(&title, 40)).size(16.0).strong().color(th.text));
            ui.add_space(4.0);
            let mut parts = vec![format!("{} file{}", folderinfo::group(files), if files == 1 { "" } else { "s" })];
            if folders > 0 {
                parts.push(format!("{} folder{}", folderinfo::group(folders), if folders == 1 { "" } else { "s" }));
            }
            parts.push(human_size(bytes));
            ui.label(RichText::new(parts.join("  ·  ")).color(th.text_weak));
            ui.add_space(6.0);
            if !done {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("Still searching…").color(th.text_weak));
                });
            }
            ui.add_space(10.0);
            ui.label(RichText::new("Select an item to preview it").color(th.text_faint));
        });
    }

    /// The live picture of the folder you're in (right pane, nothing selected).
    pub fn insights(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        // Search results aren't a folder to look inside (hunt A B12: this
        // used to say "Looking inside…" forever): sum up the results instead.
        if self.tab_ref().search.is_some() {
            self.search_insights(ui);
            return;
        }
        let Some(dir) = self.tab_ref().loc.folder().map(Path::to_path_buf) else {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| ui.label(RichText::new("Select an item to preview it").color(th.text_faint)));
            return;
        };
        let title = self.tab_ref().loc.title();
        let Some((_, s)) = self.current_summary() else {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(96.0, 78.0), Sense::hover());
                icons::folder(ui.painter(), r, th.folder);
                ui.add_space(6.0);
                ui.label(RichText::new(&title).size(16.0).strong());
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("Looking inside…").color(th.text_weak));
                });
            });
            return;
        };
        let w = ui.available_width();
        // Header: a small face, the name, what it is.
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(46.0, 38.0), Sense::hover());
            icons::folder(ui.painter(), r, th.folder);
            ui.vertical(|ui| {
                ui.label(RichText::new(truncate(&title, 34)).size(16.0).strong().color(th.text));
                let kind = match &s.git {
                    Some(b) => format!("Git repo · {b}"),
                    None => s.kind.label().to_string(),
                };
                ui.label(RichText::new(kind).color(th.accent).small());
            });
        });
        ui.add_space(10.0);
        // All its numbers are 0 then, and would look like an empty folder.
        if s.unknown() {
            ui.label(RichText::new(folderinfo::UNKNOWN).color(th.text_weak));
            return;
        }

        // Size, files and folders.
        let overview = agentcopy::folder_summary(&dir, &s);
        self.insight_card(ui, "Size", Some(overview), |_, ui| {
            ui.label(RichText::new(s.size_label()).size(24.0).color(th.text));
            ui.label(RichText::new(format!("{}  ·  {} folders  ·  {} items here", s.files_label(), folderinfo::group(s.dirs), folderinfo::group(s.items()))).color(th.text_weak).small());
            let note = if s.from_scan {
                Some("Totals from the last space scan.".into())
            } else if s.partial {
                Some("A big tree: this counts the first part. What's using space gives the exact total.".into())
            } else {
                s.unread_label()
            };
            if let Some(n) = note {
                ui.label(RichText::new(n).color(th.text_faint).small());
            }
        });

        // The type ring.
        if !s.types.is_empty() {
            let by_size = self.settings.insights_by_size;
            let tops = if by_size { s.top_by_size(6) } else { s.top_by_count(6) };
            let total: u64 = s.types.iter().map(|t| if by_size { t.bytes } else { t.files }).sum::<u64>().max(1);
            let copy = agentcopy::folder_types(&dir, &s, by_size);
            let mut flip = false;
            self.insight_card(ui, "What's in it", Some(copy), |_, ui| {
                ui.horizontal(|ui| {
                    if ui.selectable_label(by_size, "By size").clicked() && !by_size {
                        flip = true;
                    }
                    if ui.selectable_label(!by_size, "By count").clicked() && by_size {
                        flip = true;
                    }
                });
                ui.horizontal(|ui| {
                    let d = 96.0;
                    let (r, _) = ui.allocate_exact_size(vec2(d, d), Sense::hover());
                    let mut m = egui::Mesh::default();
                    let c = r.center();
                    let mut a = -std::f32::consts::FRAC_PI_2;
                    crate::space::view::annulus(&mut m, c, d * 0.32, d * 0.48, 0.0, std::f32::consts::TAU, th.line);
                    for t in &tops {
                        let v = if by_size { t.bytes } else { t.files };
                        let sweep = std::f32::consts::TAU * v as f32 / total as f32;
                        if sweep > 0.01 {
                            crate::space::view::annulus(&mut m, c, d * 0.32, d * 0.48, a, a + sweep, icons::kind_color(t.kind));
                        }
                        a += sweep;
                    }
                    ui.painter().add(m);
                    ui.vertical(|ui| {
                        for t in &tops {
                            let v = if by_size { t.bytes } else { t.files };
                            ui.horizontal(|ui| {
                                let (dr, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                                ui.painter().circle_filled(dr.center(), 4.5, icons::kind_color(t.kind));
                                let val = if by_size { entries::human_size(t.bytes) } else { folderinfo::group(t.files) };
                                ui.label(RichText::new(format!("{}  {:.0}%", folderinfo::kind_label(t.kind), v as f64 * 100.0 / total as f64)).color(th.text).small());
                                ui.label(RichText::new(val).color(th.text_faint).small());
                            });
                        }
                    });
                });
            });
            if flip {
                self.settings.insights_by_size = !by_size;
                self.save_soon();
            }
        }

        // Activity.
        let year: u32 = s.activity.iter().sum();
        let act = agentcopy::folder_activity(&dir, &s);
        self.insight_card(ui, "Activity", Some(act), |_, ui| {
            let when = if s.newest > 0 { format!("Last change {}", folderinfo::ago(s.newest, folderinfo::now_secs())) } else { "No changes seen".into() };
            ui.label(RichText::new(when).color(th.text));
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), Sense::hover());
            faces::activity_bars(ui.painter(), r, &s, &th);
            ui.label(RichText::new(format!("{} files changed in the last year", folderinfo::group(year as u64))).color(th.text_faint).small());
        });

        // Biggest items.
        if !s.biggest.is_empty() {
            let copy = agentcopy::folder_biggest(&dir, &s);
            let max = s.biggest.first().map(|x| x.1).unwrap_or(1).max(1);
            self.insight_card(ui, "Biggest here", Some(copy), |app, ui| {
                for (p, b, is_dir) in &s.biggest {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_filled(r, CornerRadius::same(6), th.hover);
                    }
                    let ir = Rect::from_min_size(r.min + vec2(4.0, 6.0), vec2(16.0, 16.0));
                    if *is_dir {
                        icons::folder(ui.painter(), ir, th.folder);
                    } else {
                        let ext = entries::ext_of(&name);
                        icons::file(ui.painter(), ir, entries::kind_of(&ext, false), "", th.dark);
                    }
                    let chars = ((r.width() - 100.0) / 7.0).max(6.0) as usize;
                    ui.painter().text(pos2(r.left() + 26.0, r.top() + 10.0), Align2::LEFT_CENTER, truncate(&name, chars), FontId::proportional(13.0), th.text);
                    ui.painter().text(pos2(r.right() - 4.0, r.top() + 10.0), Align2::RIGHT_CENTER, entries::human_size(*b), FontId::proportional(11.5), th.text_weak);
                    let bar = Rect::from_min_size(pos2(r.left() + 26.0, r.top() + 22.0), vec2(r.width() - 30.0, 3.0));
                    ui.painter().rect_filled(bar, CornerRadius::same(2), th.line);
                    ui.painter().rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * *b as f32 / max as f32, 3.0)), CornerRadius::same(2), th.accent.gamma_multiply(0.8));
                    if resp.clicked() {
                        app.actions.push(if *is_dir { Action::Open(p.clone()) } else { Action::Reveal(p.clone()) });
                    }
                    resp.on_hover_text(if *is_dir { "Open" } else { "Show it" });
                }
            });
        }

        // Live changes from the folder watcher.
        let changes = self.tab_ref().changes.clone();
        if !changes.is_empty() {
            let now = self.now;
            self.insight_card(ui, "Just now", None, |_, ui| {
                for c in changes.iter().rev().take(5) {
                    let mut parts = Vec::new();
                    if c.added > 0 {
                        parts.push(format!("{} added", c.added));
                    }
                    if c.removed > 0 {
                        parts.push(format!("{} removed", c.removed));
                    }
                    if c.modified > 0 {
                        parts.push(format!("{} changed", c.modified));
                    }
                    let mins = ((now - c.at) / 60.0) as i64;
                    let when = if mins < 1 { "just now".to_string() } else { format!("{mins} min ago") };
                    ui.label(RichText::new(format!("{}, {when}", parts.join(", "))).color(th.text).small());
                }
            });
            ui.ctx().request_repaint_after(std::time::Duration::from_secs(30));
        }

        // What could go, from the space scan.
        let reclaim = self.reclaim_here(&dir);
        self.insight_card(ui, "Space you could get back", reclaim.as_ref().map(|(c, _)| c.clone()), |app, ui| match &reclaim {
            Some((_, lines)) if !lines.is_empty() => {
                for l in lines {
                    ui.label(RichText::new(l).color(th.text).small());
                }
            }
            Some(_) => {
                ui.label(RichText::new("Nothing obvious: no build junk, caches or duplicates found here.").color(th.text_weak).small());
            }
            None => {
                ui.label(RichText::new("Scan this folder to see build junk, caches and duplicates.").color(th.text_weak).small());
                if ui.button("What's using space here").clicked() {
                    app.actions.push(Action::Analyze(dir.clone()));
                }
            }
        });

        // Compression estimate (started by a click: it reads file contents).
        let key = vec![dir.clone()];
        let est = self.estimates.get(&key).and_then(|j| j.result());
        let copy = est.as_ref().map(agentcopy::compression);
        self.insight_card(ui, "Compression estimate", copy, |app, ui| {
            app.estimate_body(ui, &key, false);
        });

        // Quick actions.
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Tree map").on_hover_text("This folder as a map of blocks, by size or count").clicked() {
                self.actions.push(Action::TreeMap(dir.clone()));
            }
            if ui.button("Open whole subtree").on_hover_text("Every file below this folder in one list").clicked() {
                self.actions.push(Action::Subtree(dir.clone()));
            }
            if ui.button("What's using space").clicked() {
                self.actions.push(Action::Analyze(dir.clone()));
            }
            if ui.button("Ask Claude").on_hover_text("Open a Claude chat about this folder").clicked() {
                self.actions.push(Action::AskClaude(vec![dir.clone()]));
            }
            if ui.button("Terminal here").clicked() {
                self.actions.push(Action::Terminal(dir.clone()));
            }
            if ui.button("Faces…").on_hover_text("Choose which faces folders show").clicked() {
                self.fui.decks_open = true;
            }
        });
        ui.add_space(4.0);
        ui.label(RichText::new(dir.display().to_string()).color(th.text_faint).small());
        let _ = w;
    }

    /// Build junk, caches and duplicates under `dir`, from a space scan
    /// that covers it: (the copies, lines to show). None without a scan.
    fn reclaim_here(&self, dir: &Path) -> Option<(AgentCopy, Vec<String>)> {
        let r = self.space.result.iter().chain(self.space.cache.values()).find(|r| dir.starts_with(&r.root))?;
        let junk: Vec<_> = r.analysis.junk.iter().filter(|j| j.path.starts_with(dir)).collect();
        let jb: u64 = junk.iter().map(|j| j.bytes).sum();
        let dupes: Vec<_> = r.analysis.dupes.iter().filter(|d| d.paths.iter().filter(|p| p.starts_with(dir)).count() >= 1 && d.paths.len() > 1).collect();
        let db: u64 = dupes.iter().map(|d| d.size * (d.paths.iter().filter(|p| p.starts_with(dir)).count() as u64).min(d.paths.len() as u64 - 1)).sum();
        let mut lines = Vec::new();
        if jb > 0 {
            lines.push(format!("{} of build junk and caches ({} folders)", entries::human_size(jb), junk.len()));
        }
        if db > 0 {
            lines.push(format!("{} in likely duplicates ({} files)", entries::human_size(db), dupes.len()));
        }
        Some((agentcopy::reclaim(dir, &junk, &dupes, jb, db), lines))
    }

    /// A calm card: a title, two copy buttons (readable, and JSON for
    /// agents), and its contents.
    fn insight_card(&mut self, ui: &mut egui::Ui, title: &str, copy: Option<AgentCopy>, add: impl FnOnce(&mut App, &mut egui::Ui)) {
        let th = self.theme;
        egui::Frame::new().fill(th.card).corner_radius(12).inner_margin(12).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).color(th.text_weak).small().strong());
                if let Some(c) = &copy {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(w) = agentcopy::buttons(ui, th.text_faint) {
                            let msg = agentcopy::copy(ui.ctx(), c, w);
                            self.toast(msg);
                        }
                    });
                }
            });
            ui.add_space(2.0);
            add(self, ui);
        });
        ui.add_space(8.0);
    }

    // ------------------------------------------------------------ deck editor

    pub fn decks_window(&mut self, ctx: &egui::Context) {
        if !self.fui.decks_open {
            return;
        }
        let th = self.theme;
        let mut open = true;
        let here = self.current_dir();
        let screen = ctx.screen_rect();
        let mut changed = false;
        egui::Window::new("Folder faces")
            .open(&mut open)
            .collapsible(false)
            .default_width(520.0_f32.min(screen.width() - 40.0))
            .max_width(screen.width() - 40.0)
            .max_height(screen.height() - 80.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                    ui.label(RichText::new("Shift+wheel (or Shift+click) on a folder flips through its deck of faces. Each kind of folder has a smart deck; change it here.").color(th.text_weak).small());
                    ui.add_space(8.0);
                    ui.label(RichText::new("By kind of folder").strong());
                    for k in folderinfo::FolderKind::ALL {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(k.label()).color(th.text));
                            let custom = self.settings.face_decks.by_kind.contains_key(&k);
                            if custom && ui.small_button("Smart default").on_hover_text("Go back to the built-in deck").clicked() {
                                self.settings.face_decks.by_kind.remove(&k);
                                changed = true;
                            }
                        });
                        let mut deck = self.settings.face_decks.kind_deck(k);
                        if faces::deck_editor(ui, ("kind", k), &mut deck) {
                            self.settings.face_decks.by_kind.insert(k, deck);
                            changed = true;
                        }
                    }
                    ui.add_space(12.0);
                    ui.separator();
                    ui.label(RichText::new("Rules for places").strong());
                    ui.label(RichText::new("A rule sets the deck for a folder and everything below it, its parents, or just that folder. The nearest rule wins.").color(th.text_weak).small());
                    let mut remove = None;
                    let n = self.settings.face_decks.rules.len();
                    for i in 0..n {
                        ui.add_space(6.0);
                        let r = &mut self.settings.face_decks.rules[i];
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(truncate(&r.path.display().to_string(), 46)).color(th.text)).on_hover_text(r.path.display().to_string());
                            egui::ComboBox::from_id_salt(("reach", i)).selected_text(r.reach.label()).show_ui(ui, |ui| {
                                for reach in Reach::ALL {
                                    if ui.selectable_label(r.reach == reach, reach.label()).clicked() {
                                        r.reach = reach;
                                        changed = true;
                                    }
                                }
                            });
                            if ui.small_button("Remove").clicked() {
                                remove = Some(i);
                            }
                        });
                        if faces::deck_editor(ui, ("rule", i), &mut r.faces) {
                            changed = true;
                        }
                    }
                    if let Some(i) = remove {
                        self.settings.face_decks.rules.remove(i);
                        changed = true;
                    }
                    ui.add_space(8.0);
                    if let Some(d) = &here {
                        if ui.button(format!("Add a rule for {}", truncate(&self.tab_ref().loc.title(), 30))).on_hover_text(d.display().to_string()).clicked() {
                            self.settings.face_decks.set_rule(d.clone(), Reach::Down, vec![Face::Heavy, Face::Types, Face::Peek]);
                            changed = true;
                        }
                    }
                });
            });
        if changed {
            self.save_soon();
        }
        self.fui.decks_open = open;
    }
}

/// Search results summed up: (files, folders, bytes of the files).
pub fn search_totals<'a>(rows: impl Iterator<Item = &'a Entry>) -> (u64, u64, u64) {
    rows.fold((0, 0, 0), |(f, d, b), e| if e.is_dir { (f, d + 1, b) } else { (f + 1, d, b + e.size) })
}

/// Small helper so `folder_face` callers can skip the face for links.
pub fn shows_face(e: &Entry) -> bool {
    // An Easter egg theme takes faces away: the joke is the plain folder.
    e.is_dir && !e.is_link && crate::eggs::active().is_none()
}

/// A row's value for an extra column (None sorts last). Asking also keeps
/// the folder's summary wanted this frame (`FolderInfo::end_frame`).
pub fn extra_key_of(folders: &mut crate::folderinfo::FolderInfo, e: &Entry, c: ExtraCol) -> Option<u64> {
    if !e.is_dir {
        return match c {
            ExtraCol::FolderSize => Some(e.size),
            ExtraCol::Newest => e.modified.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()),
            ExtraCol::TypeMix => Some(e.kind as u64),
            _ => None,
        };
    }
    let s = folders.get(&e.path, e.modified)?;
    Some(match c {
        ExtraCol::FolderSize => s.bytes,
        ExtraCol::Items => s.items(),
        ExtraCol::Subfolders => s.direct_dirs,
        ExtraCol::Newest => s.newest.max(0) as u64,
        ExtraCol::TypeMix => s.top_by_size(1).first().map(|t| t.kind as u64).unwrap_or(u64::MAX),
    })
}

/// One frame of `App::apply_extra_sort`: every folder row is asked for (so
/// the order settles), and `visible` is reordered only when the rows or the
/// arrived summaries changed since `sorted`.
pub fn extra_sort_pass(folders: &mut crate::folderinfo::FolderInfo, t: &mut crate::tab::Tab, col: ExtraCol, desc: bool, folders_first: bool, sorted: &mut (u64, u64)) {
    let fp = |v: &[usize]| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        v.hash(&mut h);
        h.finish()
    };
    // Every folder here is asked for, so the order settles. Rows are read
    // in place: this runs every frame, so no clones.
    let keys: Vec<Option<u64>> = t.visible.iter().map(|&i| t.entries.get(i).and_then(|e| extra_key_of(folders, e, col))).collect();
    let now = (fp(&t.visible), folders.arrivals);
    if now == *sorted {
        return;
    }
    let rows: Vec<&Entry> = t.visible.iter().filter_map(|&i| t.entries.get(i)).collect();
    if rows.len() != keys.len() {
        return; // visible points past entries: wait for the next listing
    }
    let mut order: Vec<usize> = (0..t.visible.len()).collect();
    order.sort_by(|&a, &b| {
        if folders_first && rows[a].is_dir != rows[b].is_dir {
            return rows[b].is_dir.cmp(&rows[a].is_dir);
        }
        match (keys[a], keys[b]) {
            (Some(x), Some(y)) => {
                let o = x.cmp(&y);
                if desc { o.reverse() } else { o }
            }
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then_with(|| entries::natural_cmp(&rows[a].name, &rows[b].name))
    });
    drop(rows);
    let focus_path = t.focus.and_then(|f| t.visible_entry(f)).map(|e| e.path.clone());
    t.visible = order.iter().map(|&i| t.visible[i]).collect();
    if let Some(p) = focus_path {
        t.focus = t.visible.iter().position(|&i| t.entries[i].path == p);
    }
    *sorted = (fp(&t.visible), folders.arrivals);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_results_sum_up() {
        let rows = crate::perfbench::fake_entries(200);
        let (files, folders, bytes) = search_totals(rows.iter());
        assert_eq!(files + folders, 200);
        assert_eq!(folders, rows.iter().filter(|e| e.is_dir).count() as u64);
        assert_eq!(bytes, rows.iter().filter(|e| !e.is_dir).map(|e| e.size).sum::<u64>());
        assert_eq!(search_totals([].iter()), (0, 0, 0));
    }

    #[test]
    fn extra_sort_orders_rows_and_keeps_focus() {
        let mut folders = crate::folderinfo::FolderInfo::new(std::sync::Arc::new(|| {}));
        let mut t = crate::tab::Tab::new(crate::tab::Location::Computer);
        t.entries = crate::perfbench::fake_entries(200);
        t.visible = (0..t.entries.len()).collect();
        t.focus = Some(7);
        let focused = t.entries[7].path.clone();
        let mut sorted = (0, 0);
        extra_sort_pass(&mut folders, &mut t, ExtraCol::FolderSize, true, true, &mut sorted);
        let rows: Vec<&Entry> = t.visible.iter().map(|&i| &t.entries[i]).collect();
        let dirs = rows.iter().take_while(|e| e.is_dir).count();
        assert_eq!(dirs, rows.iter().filter(|e| e.is_dir).count(), "folders first");
        assert!(rows[dirs..].windows(2).all(|w| w[0].size >= w[1].size), "files biggest first");
        assert_eq!(t.visible_entry(t.focus.unwrap()).unwrap().path, focused, "focus follows its row");
        let before = t.visible.clone();
        extra_sort_pass(&mut folders, &mut t, ExtraCol::FolderSize, true, true, &mut sorted);
        assert_eq!(t.visible, before, "an unchanged frame keeps the order");
    }

    /// One steady-state frame of the extra-column sort on a 100k-row folder
    /// listing (one row in fifty a folder): the work done every frame while
    /// an extra column is sorted, even when nothing changed.
    /// `cargo test --release perfbench_extra_sort -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn perfbench_extra_sort_frame() {
        let mut folders = crate::folderinfo::FolderInfo::new(std::sync::Arc::new(|| {}));
        folders.budget = (0, 0);
        let mut t = crate::tab::Tab::new(crate::tab::Location::Computer);
        t.entries = crate::perfbench::fake_entries(100_000);
        t.visible = (0..t.entries.len()).collect();
        let mut sorted = (0, 0);
        extra_sort_pass(&mut folders, &mut t, ExtraCol::FolderSize, true, true, &mut sorted);
        folders.end_frame();
        let mut times = Vec::new();
        for _ in 0..30 {
            folders.poll(|_| None);
            let s = std::time::Instant::now();
            extra_sort_pass(&mut folders, &mut t, ExtraCol::FolderSize, true, true, &mut sorted);
            times.push(s.elapsed());
            folders.end_frame();
        }
        times.sort();
        println!("extra-column sort, 100k rows, one frame: median {:.2} ms, worst {:.2} ms", times[15].as_secs_f64() * 1e3, times[29].as_secs_f64() * 1e3);
    }
}
