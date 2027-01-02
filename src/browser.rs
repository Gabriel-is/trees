//! The files view (thumbnail grid and details list), the preview pane, the
//! Shift+right-click info card, and the plain menu used where there's no
//! native shell menu.

use std::path::{Path, PathBuf};

use eframe::egui::{self, pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Key, Layout, Pos2, Rect, RichText, Sense, Stroke};

use crate::app::{truncate, Action, App, InfoCard, TreesMenu};
use crate::cloud;
use crate::columns::{self, Col};
use crate::entries::{self, human_size, Entry, Kind};
use crate::icons::{self, Icon};
use crate::preview::{self, clock, MediaInfo, Player};
use crate::settings::{ExtraCol, ViewMode};
use crate::tab::Location;

/// What's being dragged around inside trees.
#[derive(Clone)]
pub struct DragFiles(pub Vec<PathBuf>);

const GAP: f32 = 8.0;
const NAME_H: f32 = 40.0;
const ROW_H: f32 = 28.0;
const HEADER_H: f32 = 26.0;

/// In place of a picture in the preview pane: a spinner while it's being read.
fn no_picture(ui: &mut egui::Ui, th: &crate::theme::Theme, w: f32, looked: bool) {
    if looked {
        ui.label(RichText::new("Couldn't show this picture").color(th.text_weak));
        return;
    }
    let (r, _) = ui.allocate_exact_size(vec2(w, w * 0.6), Sense::hover());
    ui.painter().rect_filled(r, CornerRadius::same(8), th.card);
    ui.put(Rect::from_center_size(r.center(), vec2(20.0, 20.0)), egui::Spinner::new());
}

impl App {
    pub fn files_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let th = self.theme;
        if self.tab_ref().loc == Location::Computer && self.tab_ref().search.is_none() {
            self.computer_view(ui);
            return;
        }
        let tab = self.tab_ref();
        if let Some(e) = &tab.error {
            centered_note(ui, &th, "Can't open this folder", e);
            return;
        }
        if tab.entries.is_empty() && tab.loading.is_some() {
            ui.centered_and_justified(|ui| ui.spinner());
            return;
        }
        if tab.visible.is_empty() && tab.search.as_ref().is_none_or(|s| s.done.load(std::sync::atomic::Ordering::Relaxed)) {
            let (title, body) = if tab.search.is_some() {
                {
                let s = tab.search.as_ref().unwrap();
                let everywhere = tab.loc == Location::Computer || (!s.listing && s.everywhere);
                let base = if s.listing { "Nothing here.".to_string() } else if everywhere { "Nothing on this PC matches.".to_string() } else { "Nothing below this folder matches. The folder button in the search box searches every drive.".to_string() };
                ("No results", base)
            }
            } else if !tab.filter.is_empty() {
                ("No matches", format!("Nothing here matches \"{}\".", tab.filter))
            } else {
                match &tab.loc {
                    Location::Shelf(_) => ("Nothing on this shelf", if tab.notes.is_empty() { "Right-click a file or folder and choose Put on shelf, or drag it here in the sidebar.".to_string() } else { tab.notes.join("\n") }),
                    _ => ("This folder is empty", String::new()),
                }
            };
            let r = ui.interact(ui.max_rect(), egui::Id::new("empty-bg"), Sense::click());
            if r.secondary_clicked() {
                let shift = ctx.input(|i| i.modifiers.shift);
                self.actions.push(Action::BackgroundMenu { extended: shift });
            }
            if let Some(d) = self.tab_ref().loc.folder().map(Path::to_path_buf) {
                if let Some(p) = r.dnd_release_payload::<DragFiles>() {
                    let copy = ctx.input(|i| i.modifiers.ctrl);
                    self.actions.push(Action::DropOn { target: d, paths: p.0.clone(), copy });
                }
            }
            centered_note(ui, &th, title, &body);
            return;
        }
        if self.tab_ref().search.as_ref().is_some_and(|s| s.listing) {
            self.library_bar(ui);
        } else if self.tab_ref().loc.shelf().is_some() && self.tab_ref().search.is_none() {
            self.shelf_bar(ui);
        }
        match self.settings.view {
            ViewMode::Grid => self.grid_view(ui, ctx),
            ViewMode::Details => self.details_view(ui, ctx),
        }
        // A label follows the pointer while dragging files. Past the
        // window's edge (over another app, the desktop) Windows' own drag and
        // drop takes over, so the files can be dropped anywhere Explorer's
        // can (BUGS-wed #1). Inside trees, egui's drag stays in charge.
        if let Some(p) = egui::DragAndDrop::payload::<DragFiles>(ctx) {
            if ctx.input(|i| i.pointer.primary_down()) && crate::shell::pointer_outside_window(self.hwnd) {
                egui::DragAndDrop::clear_payload(ctx);
                self.actions.push(Action::DragOut(p.0.clone()));
            } else if let Some(pos) = ctx.pointer_latest_pos() {
                let n = p.0.len();
                let text = if n == 1 { p.0[0].file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() } else { format!("{n} items") };
                let copy = ctx.input(|i| i.modifiers.ctrl);
                egui::Area::new(egui::Id::new("drag-label")).order(egui::Order::Tooltip).fixed_pos(pos + vec2(14.0, 10.0)).interactable(false).show(ctx, |ui| {
                    egui::Frame::new().fill(th.accent).corner_radius(6).inner_margin(egui::Margin::symmetric(8, 4)).show(ui, |ui| {
                        ui.label(RichText::new(format!("{}{}", if copy { "+ " } else { "" }, truncate(&text, 40))).color(Color32::WHITE).small());
                    });
                });
            }
        }
    }

    // ------------------------------------------------------------ This PC

    fn computer_view(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(10.0);
            ui.label(RichText::new("Drives").size(15.0).strong().color(th.text));
            ui.add_space(6.0);
            if self.drives.is_empty() {
                // The first list is still being read (just started).
                ui.spinner();
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(12.0, 12.0);
                for d in self.drives.clone() {
                    let (rect, resp) = ui.allocate_exact_size(vec2(280.0, 74.0), Sense::click());
                    let bg = if resp.hovered() { th.hover } else { th.card };
                    ui.painter().rect_filled(rect, CornerRadius::same(12), bg);
                    icons::paint(ui.painter(), Rect::from_min_size(rect.min + vec2(14.0, 16.0), vec2(30.0, 30.0)), Icon::Drive, th.accent);
                    let x = rect.left() + 56.0;
                    ui.painter().text(pos2(x, rect.top() + 18.0), Align2::LEFT_CENTER, truncate(&d.label, 30), FontId::proportional(14.0), th.text);
                    let used = d.used().unwrap_or(0.0);
                    let br = Rect::from_min_size(pos2(x, rect.top() + 34.0), vec2(rect.right() - x - 14.0, 6.0));
                    if d.same_as.is_none() {
                        ui.painter().rect_filled(br, CornerRadius::same(3), th.line);
                    }
                    let col = if used > 0.9 { th.danger } else if used > 0.75 { th.warn } else { th.accent };
                    ui.painter().rect_filled(Rect::from_min_size(br.min, vec2(br.width() * used, 6.0)), CornerRadius::same(3), col);
                    ui.painter().text(pos2(x, rect.top() + 56.0), Align2::LEFT_CENTER, d.space_text(), FontId::proportional(12.0), th.text_weak);
                    if resp.clicked() {
                        self.actions.push(Action::Open(d.mount.clone()));
                    }
                    if resp.middle_clicked() {
                        self.actions.push(Action::OpenNewTab(d.mount.clone()));
                    }
                    let m = d.mount.clone();
                    resp.context_menu(|ui| {
                        if ui.button("Open in new tab").clicked() {
                            self.actions.push(Action::OpenNewTab(m.clone()));
                            ui.close_menu();
                        }
                        if ui.button("What's using space").clicked() {
                            self.actions.push(Action::Analyze(m.clone()));
                            ui.close_menu();
                        }
                        if ui.button("Properties").clicked() {
                            self.actions.push(Action::Properties(vec![m.clone()]));
                            ui.close_menu();
                        }
                    });
                }
            });
            ui.add_space(18.0);
            ui.label(RichText::new("Folders").size(15.0).strong().color(th.text));
            ui.add_space(6.0);
            let folders: Vec<(Icon, &str, Option<PathBuf>)> = vec![
                (Icon::Desktop, "Desktop", dirs::desktop_dir()),
                (Icon::Documents, "Documents", dirs::document_dir()),
                (Icon::Downloads, "Downloads", dirs::download_dir()),
                (Icon::Pictures, "Pictures", dirs::picture_dir()),
                (Icon::Music, "Music", dirs::audio_dir()),
                (Icon::Videos, "Videos", dirs::video_dir()),
            ];
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(12.0, 12.0);
                for (icon, label, p) in folders {
                    let Some(p) = p.filter(|p| self.dirs.is_dir(p)) else { continue };
                    let (rect, resp) = ui.allocate_exact_size(vec2(180.0, 52.0), Sense::click());
                    ui.painter().rect_filled(rect, CornerRadius::same(10), if resp.hovered() { th.hover } else { th.card });
                    icons::paint(ui.painter(), Rect::from_min_size(rect.min + vec2(14.0, 14.0), vec2(24.0, 24.0)), icon, th.accent);
                    ui.painter().text(rect.left_center() + vec2(50.0, 0.0), Align2::LEFT_CENTER, label, FontId::proportional(14.0), th.text);
                    if resp.clicked() {
                        self.actions.push(Action::Open(p.clone()));
                    }
                    if resp.middle_clicked() {
                        self.actions.push(Action::OpenNewTab(p.clone()));
                    }
                }
            });
        });
    }

    // ------------------------------------------------------------ shared item handling

    fn item_response(&mut self, ctx: &egui::Context, resp: &egui::Response, vi: usize, e: &Entry) {
        let m = ctx.input(|i| i.modifiers);
        // A Shift+click that flipped a folder's face doesn't select.
        if resp.clicked() && !std::mem::take(&mut self.fui.eat_click) {
            self.tab().click(vi, m.command, m.shift);
            self.info = None;
        }
        // Both clicks must hit this item (egui only checks the time).
        if crate::clickguard::double_clicked(resp, &e.path) {
            self.actions.push(Action::Open(e.path.clone()));
        }
        if resp.middle_clicked() && e.is_dir {
            self.actions.push(Action::OpenNewTab(e.path.clone()));
        }
        if resp.secondary_clicked() {
            if !self.tab_ref().selected.contains(&e.path) {
                self.tab().click(vi, false, false);
            }
            if m.shift {
                self.actions.push(Action::Info(e.path.clone()));
            } else {
                self.actions.push(Action::ContextMenu { extended: m.alt });
            }
        }
        if resp.drag_started() && !self.tab_ref().selected.contains(&e.path) {
            self.tab().click(vi, false, false);
        }
        if resp.dragged() {
            resp.dnd_set_drag_payload(DragFiles(self.tab_ref().selected_paths()));
        }
        if e.is_dir {
            if let Some(p) = resp.dnd_release_payload::<DragFiles>() {
                self.actions.push(Action::DropOn { target: e.path.clone(), paths: p.0.clone(), copy: m.ctrl });
            }
        }
    }

    /// Files let go over the empty space go into the current folder. Call it
    /// after the items: egui's `contains_pointer` is true for every widget
    /// under the pointer, so whoever asks first takes the payload. A folder
    /// tile has to get it before the background behind it does.
    fn background_drop(&mut self, ctx: &egui::Context, bg: &egui::Response) {
        // Search results and whole-subtree lists come from many folders:
        // letting go there mustn't move files up into the one searched.
        if self.tab_ref().search.is_some() {
            return;
        }
        if let Some(d) = self.tab_ref().loc.folder().map(Path::to_path_buf) {
            if let Some(p) = bg.dnd_release_payload::<DragFiles>() {
                let copy = ctx.input(|i| i.modifiers.ctrl);
                self.actions.push(Action::DropOn { target: d, paths: p.0.clone(), copy });
            }
        }
    }

    /// The empty space behind the items: clear selection, folder menu, rubber
    /// band. Drops go through [`Self::background_drop`] after the items.
    fn background(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, rect: Rect, item_rects: &dyn Fn(Rect) -> Vec<usize>) -> egui::Response {
        let th = self.theme;
        let bg = ui.interact(rect, egui::Id::new(("files-bg", self.active)), Sense::click_and_drag());
        let m = ctx.input(|i| i.modifiers);
        if bg.clicked() && !m.command && !m.shift {
            let t = self.tab();
            t.selected.clear();
            t.focus = None;
            self.info = None;
        }
        if bg.secondary_clicked() {
            self.tab().selected.clear();
            self.actions.push(Action::BackgroundMenu { extended: m.shift });
        }
        // Rubber band, kept in content coordinates so it survives scrolling.
        let origin = rect.min;
        if bg.drag_started() {
            if let Some(p) = bg.interact_pointer_pos() {
                self.tab().band = Some(pos2(p.x - origin.x, p.y - origin.y));
                if !m.command {
                    self.tab().selected.clear();
                }
            }
        }
        if let (Some(start), Some(now)) = (self.tab_ref().band, ctx.pointer_latest_pos()) {
            if bg.dragged() || bg.drag_stopped() {
                let a = origin + start.to_vec2();
                let r = Rect::from_two_pos(a, now);
                ui.painter().rect(r, CornerRadius::same(3), th.accent.gamma_multiply(0.15), Stroke::new(1.0_f32, th.accent), egui::StrokeKind::Inside);
                let hits = item_rects(Rect::from_two_pos(start, pos2(now.x - origin.x, now.y - origin.y)));
                let t = self.tab();
                t.selected = hits.iter().filter_map(|vi| t.visible_entry(*vi).map(|e| e.path.clone())).collect();
                if let Some(l) = hits.last() {
                    t.focus = Some(*l);
                }
                // Scroll when the band reaches an edge.
                let clip = ui.clip_rect();
                if now.y > clip.bottom() - 20.0 {
                    ui.scroll_with_delta(vec2(0.0, -12.0));
                } else if now.y < clip.top() + 20.0 {
                    ui.scroll_with_delta(vec2(0.0, 12.0));
                }
            }
            if bg.drag_stopped() || !bg.dragged() {
                self.tab().band = None;
            }
        }
        bg
    }

    // ------------------------------------------------------------ grid

    /// A library's header: how much there is, and the folders holding most
    /// of it as chips that narrow the list (the folder structure as a filter).
    fn library_bar(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        let hidden = self.settings.show_hidden;
        let folders = self.tabs[self.active].library_folders(14);
        let tab = &self.tabs[self.active];
        let bytes: u64 = tab.visible.iter().filter_map(|&i| tab.entries.get(i)).map(|e| e.size).sum();
        let under = tab.lib_folder.clone();
        let mut pick: Option<Option<PathBuf>> = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{} files  ·  {}", tab.visible.len(), human_size(bytes))).color(th.text).strong());
            if let Some(u) = &under {
                ui.label(RichText::new(format!("in {}", u.display())).color(th.text_weak));
            }
        });
        egui::ScrollArea::horizontal().id_salt("lib-folders").max_height(36.0).show(ui, |ui| {
            ui.horizontal(|ui| {
                let chip = |ui: &mut egui::Ui, on: bool, text: String, tip: String| -> bool {
                    let b = egui::Button::new(RichText::new(text).color(if on { Color32::WHITE } else { th.text }).size(12.5)).fill(if on { th.accent } else { th.card }).corner_radius(12.0);
                    ui.add(b).on_hover_text(tip).clicked()
                };
                let (all, all_tip) = if tab.search.as_ref().is_some_and(|s| s.library.is_some()) { ("Everywhere", "Every one on this PC") } else { ("All of it", "Every file below this folder") };
                if chip(ui, under.is_none(), all.into(), all_tip.into()) {
                    pick = Some(None);
                }
                for (p, n, b) in &folders {
                    let name = p.file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string());
                    if chip(ui, under.as_ref() == Some(p), format!("{}  {n}", truncate(&name, 22)), format!("{}\n{n} files, {}", p.display(), human_size(*b))) {
                        pick = Some(if under.as_ref() == Some(p) { None } else { Some(p.clone()) });
                    }
                }
            });
        });
        ui.add_space(4.0);
        if let Some(p) = pick {
            let t = &mut self.tabs[self.active];
            t.lib_folder = p;
            t.refilter(hidden);
        }
    }

    fn grid_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let th = self.theme;
        // Ctrl+wheel resizes tiles.
        if ui.rect_contains_pointer(ui.max_rect()) {
            let z = ctx.input(|i| i.zoom_delta());
            if z != 1.0 {
                self.settings.tile = (self.settings.tile * z).clamp(96.0, 420.0);
                self.save_soon();
            }
        }
        let avail = ui.available_width() - 6.0;
        let tile = self.settings.tile;
        let cols = (((avail + GAP) / (tile + GAP)).floor() as usize).max(1);
        self.grid_cols = cols;
        let cw = avail / cols as f32;
        let thumb_h = (cw - GAP) * 0.68;
        let rh = thumb_h + NAME_H + GAP;
        let n = self.tab_ref().visible.len();
        let rows = n.div_ceil(cols);
        // The folder we're in, for the "share of this folder" bar on faces.
        // Only when its total is known: a share of a partial count misleads.
        let parent_bytes = self.current_summary().filter(|(_, s)| !s.partial || s.from_scan).map(|(_, s)| s.bytes);
        let total_h = rows as f32 * rh + 8.0;
        let ppp = ctx.pixels_per_point();
        self.hover_px = (((cw - GAP) * ppp) as i32, (((cw - GAP) * 9.0 / 16.0) * ppp) as i32);

        let mut sa = egui::ScrollArea::vertical().auto_shrink([false, false]).id_salt(("grid", self.active));
        if let Some(vi) = self.tab().scroll_to.take() {
            let y = (vi / cols) as f32 * rh;
            let (off, vh) = self.scroll;
            if y < off {
                sa = sa.vertical_scroll_offset(y);
            } else if y + rh > off + vh {
                sa = sa.vertical_scroll_offset(y + rh - vh);
            }
        }
        let out = sa.show_viewport(ui, |ui, viewport| {
            ui.set_height(total_h);
            let origin = ui.max_rect().min;
            let content = Rect::from_min_size(origin, vec2(avail, total_h.max(viewport.height())));
            let cell = |vi: usize| Rect::from_min_size(pos2((vi % cols) as f32 * cw, (vi / cols) as f32 * rh), vec2(cw - GAP, rh - GAP));
            let bg = self.background(ui, ctx, content, &|band: Rect| (0..n).filter(|vi| cell(*vi).intersects(band)).collect());
            let first = ((viewport.min.y / rh).floor().max(0.0) as usize) * cols;
            let last = ((((viewport.max.y / rh).ceil()) as usize + 1) * cols).min(n);
            let items: Vec<(usize, Entry)> = {
                let t = self.tab_ref();
                (first..last).filter_map(|vi| t.visible_entry(vi).map(|e| (vi, e.clone()))).collect()
            };
            for (vi, e) in items {
                let r = cell(vi).translate(origin.to_vec2());
                self.tile(ui, ctx, r, thumb_h, vi, &e, parent_bytes);
            }
            self.background_drop(ctx, &bg);
        });
        self.scroll = (out.state.offset.y, out.inner_rect.height());
        let _ = th;
    }

    #[allow(clippy::too_many_arguments)]
    fn tile(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, r: Rect, thumb_h: f32, vi: usize, e: &Entry, parent_bytes: Option<u64>) {
        let th = self.theme;
        let resp = ui.interact(r, egui::Id::new(("tile", &e.path)), Sense::click_and_drag());
        let tr = Rect::from_min_size(r.min + vec2(6.0, 6.0), vec2(r.width() - 12.0, thumb_h - 6.0));
        // A folder's face takes Shift+wheel / Shift+click before selection
        // does, so a face flip can swallow its click.
        let face_needed = crate::app::shows_face(e);
        if face_needed {
            self.face_input(ctx, tr, e, &resp);
        }
        self.item_response(ctx, &resp, vi, e);
        let (selected, focused) = {
            let t = self.tab_ref();
            (t.selected.contains(&e.path), t.focus == Some(vi))
        };
        let drop_target = e.is_dir && resp.dnd_hover_payload::<DragFiles>().is_some();
        let p = ui.painter_at(r.expand(2.0));
        if selected || drop_target {
            p.rect_filled(r, CornerRadius::same(10), th.selected);
        } else if resp.hovered() {
            p.rect_filled(r, CornerRadius::same(10), th.hover);
        }
        if focused && selected {
            p.rect_stroke(r, CornerRadius::same(10), Stroke::new(1.0_f32, th.selected_strong), egui::StrokeKind::Inside);
        }
        let cut = self.clip.as_ref().is_some_and(|(paths, cut)| *cut && paths.contains(&e.path));
        // The thumbnail, or the playing video.
        let hovered_video = e.kind == Kind::Video && !e.cloud && resp.hovered() && self.hover.is_some();
        if hovered_video {
            self.hover_wanted = Some(e.path.clone());
        }
        let playing = self.hover.as_ref().is_some_and(|h| h.path.as_ref() == Some(&e.path) && h.ready) && self.hover_tex.is_some();
        if playing {
            let vr = fit(tr, 16.0 / 9.0);
            egui::Image::new((self.hover_tex.unwrap(), vr.size())).corner_radius(6).paint_at(ui, vr);
        } else if face_needed {
            self.folder_face(ui, tr, e, resp.hovered(), parent_bytes);
        } else if e.is_dir {
            let s = tr.height().min(tr.width()) * 0.78;
            icons::folder(&p, Rect::from_center_size(tr.center(), vec2(s * 1.15, s)), th.folder);
        } else if let Some(tex) = self.thumbs.get(&e.path, e.modified, e.kind, &e.ext, e.cloud) {
            let size = tex.size_vec2();
            let ir = fit(tr, size.x / size.y.max(1.0));
            let tint = if cut { Color32::from_white_alpha(120) } else { Color32::WHITE };
            egui::Image::new((tex.id(), ir.size())).corner_radius(if ir.width() > 48.0 { 6 } else { 0 }).tint(tint).paint_at(ui, ir);
        } else {
            let s = tr.height().min(tr.width()) * 0.7;
            icons::file(&p, Rect::from_center_size(tr.center(), vec2(s * 0.8, s)), e.kind, &e.ext, th.dark);
        }
        if e.kind == Kind::Video {
            self.video_overlay(ui, ctx, tr, &e.path, resp.hovered(), playing);
        }
        if e.is_link {
            let lr = Rect::from_min_size(pos2(tr.left() + 2.0, tr.bottom() - 18.0), vec2(16.0, 16.0));
            p.rect_filled(lr, CornerRadius::same(4), th.card);
            p.text(lr.center(), Align2::CENTER_CENTER, "↗", FontId::proportional(11.0), th.accent);
        }
        if let Some(from) = self.shelf_source(&e.path) {
            let g = ui.painter().layout_no_wrap(truncate(&from, 18), FontId::proportional(11.0), Color32::WHITE);
            let lr = Rect::from_min_size(tr.min + vec2(4.0, 4.0), g.size() + vec2(10.0, 3.0));
            p.rect_filled(lr, CornerRadius::same(4), Color32::from_black_alpha(170));
            p.galley(lr.min + vec2(5.0, 1.5), g, Color32::WHITE);
        }
        // Name, or the rename box.
        let nr = Rect::from_min_size(pos2(r.left() + 4.0, r.top() + thumb_h + 4.0), vec2(r.width() - 8.0, NAME_H - 4.0));
        let renaming = self.tab_ref().rename.as_ref().is_some_and(|x| x.path == e.path);
        if renaming {
            self.rename_field(ui, ctx, Rect::from_min_size(nr.min, vec2(nr.width(), 24.0)), e.is_dir);
        } else {
            let name = display_name(e, self.settings.show_extensions);
            let mut job = egui::text::LayoutJob::simple(name, FontId::proportional(12.5), if e.hidden || cut { th.text_faint } else { th.text }, nr.width());
            job.wrap.max_rows = 2;
            job.wrap.break_anywhere = true;
            job.halign = Align::Center;
            let g = ui.fonts(|f| f.layout_job(job));
            p.galley(pos2(nr.center().x, nr.top()), g, th.text);
        }
        if resp.hovered() && !resp.dragged() && !hovered_video {
            if e.is_dir && self.settings.folder_peek {
                // Folders peek instead of a tooltip (View → Folder peek on hover).
                if let Some(at) = ctx.pointer_latest_pos() {
                    self.want_peek(e, at);
                }
            } else {
                let tip = tooltip_text(e, self.thumbs.duration(&e.path));
                resp.on_hover_text_at_pointer(tip);
            }
        }
    }

    /// Duration badge, sound toggle and track bar over a video tile; Shift+wheel skims.
    fn video_overlay(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, tr: Rect, path: &Path, hovered: bool, playing: bool) {
        let th = self.theme;
        let p = ui.painter_at(tr);
        let now = self.now;
        if let Some(d) = self.thumbs.duration(path) {
            if !playing {
                let t = clock(d);
                let w = t.len() as f32 * 6.6 + 10.0;
                let br = Rect::from_min_size(pos2(tr.right() - w - 4.0, tr.bottom() - 20.0), vec2(w, 16.0));
                p.rect_filled(br, CornerRadius::same(4), Color32::from_black_alpha(170));
                p.text(br.center(), Align2::CENTER_CENTER, t, FontId::proportional(11.0), Color32::WHITE);
            }
        }
        if !playing {
            return;
        }
        let mut save = false;
        let Some(h) = self.hover.as_mut() else { return };
        if hovered {
            if let Some(n) = preview::shift_wheel_notches(ctx) {
                h.skim(n, now);
            }
        }
        // Sound toggle, top right.
        let sr = Rect::from_min_size(pos2(tr.right() - 30.0, tr.top() + 6.0), vec2(24.0, 24.0));
        let sresp = ui.interact(sr, egui::Id::new(("snd", path)), Sense::click());
        p.circle_filled(sr.center(), 12.0, Color32::from_black_alpha(if sresp.hovered() { 200 } else { 140 }));
        icons::paint(&p, sr.shrink(5.0), if h.muted { Icon::SoundOff } else { Icon::SoundOn }, Color32::WHITE);
        if sresp.clicked() {
            h.toggle_sound();
            self.settings.hover_sound = !h.muted;
            save = true;
        }
        sresp.on_hover_text("Sound (M)");
        // Track bar, bottom; click or drag to seek.
        let bar = Rect::from_min_size(pos2(tr.left(), tr.bottom() - 10.0), vec2(tr.width(), 10.0));
        let bresp = ui.interact(bar, egui::Id::new(("bar", path)), Sense::click_and_drag());
        let show = hovered || h.bar_until > now || bresp.hovered();
        if show {
            if let Some(f) = h.fraction() {
                let line = Rect::from_min_size(pos2(bar.left(), bar.bottom() - (if bresp.hovered() { 5.0 } else { 3.0 })), vec2(bar.width(), if bresp.hovered() { 5.0 } else { 3.0 }));
                p.rect_filled(line, CornerRadius::ZERO, Color32::from_white_alpha(70));
                p.rect_filled(Rect::from_min_size(line.min, vec2(line.width() * f as f32, line.height())), CornerRadius::ZERO, th.accent);
                if h.duration > 0.0 {
                    let t = format!("{} / {}", clock(h.position), clock(h.duration));
                    let w = t.len() as f32 * 6.4 + 10.0;
                    let br = Rect::from_min_size(pos2(tr.left() + 4.0, tr.bottom() - 26.0), vec2(w, 15.0));
                    p.rect_filled(br, CornerRadius::same(4), Color32::from_black_alpha(160));
                    p.text(br.center(), Align2::CENTER_CENTER, t, FontId::proportional(10.5), Color32::WHITE);
                }
            }
        }
        if bresp.clicked() || bresp.dragged() {
            if let Some(pos) = bresp.interact_pointer_pos() {
                let f = ((pos.x - bar.left()) / bar.width()).clamp(0.0, 1.0) as f64;
                h.seek_to(f, now, bresp.clicked());
            }
        }
        if save {
            self.save_soon();
        }
    }

    fn rename_field(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, rect: Rect, is_dir: bool) {
        let tab = &mut self.tabs[self.active];
        let Some(r) = tab.rename.as_mut() else { return };
        let id = egui::Id::new(("rename", &r.path));
        let resp = ui.put(rect, egui::TextEdit::singleline(&mut r.text).id(id).font(FontId::proportional(12.5)));
        if r.fresh {
            r.fresh = false;
            resp.request_focus();
            let chars = r.text.chars().count();
            let stem = if is_dir { chars } else { r.text.rfind('.').filter(|i| *i > 0).map(|i| r.text[..i].chars().count()).unwrap_or(chars) };
            let mut st = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
            st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(stem))));
            st.store(ctx, id);
        }
        if resp.lost_focus() {
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                tab.rename = None;
            } else {
                self.actions.push(Action::CommitRename);
            }
        }
    }

    // ------------------------------------------------------------ details

    fn details_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let th = self.theme;
        self.grid_cols = 1;
        self.apply_extra_sort();
        if self.settings.details_columns.is_empty() {
            self.settings.fix_columns();
        }
        // Name takes the spare width; too many columns scroll sideways
        // instead of dropping out (columns.rs).
        let avail = ui.available_width() - 6.0;
        let (placed, total) = columns::layout(&self.settings.details_columns, avail);
        let width = total.max(avail);
        let folder_sizes = self.settings.details_extra.contains(&ExtraCol::FolderSize);
        let extra_sort = self.settings.extra_sort;
        let arrow = |d: bool| if d { "↓" } else { "↑" };
        let hoff = if total > avail { self.cols.hoff.clamp(0.0, total - avail) } else { 0.0 };

        // Header: follows the list's sideways scroll.
        let (hr, _) = ui.allocate_exact_size(vec2(avail, HEADER_H), Sense::hover());
        let hp = ui.painter_at(hr);
        let x0 = hr.left() - hoff;
        let cell_rect = |pc: &columns::Placed| Rect::from_min_size(pos2(x0 + pc.x, hr.top()), vec2(pc.w, HEADER_H));
        let mut moved: Option<(usize, f32)> = None;
        for (i, pc) in placed.iter().enumerate() {
            let r = cell_rect(pc);
            let vis = r.intersect(hr);
            if vis.width() < 1.0 {
                continue;
            }
            let resp = ui.interact(vis, egui::Id::new(("hdr", pc.col)), Sense::click_and_drag());
            let dragging_me = self.cols.dragging == Some(i);
            if resp.hovered() || dragging_me {
                hp.rect_filled(r, CornerRadius::same(5), th.hover);
            }
            // With folder sizes on, Size sorts by them (folders included).
            let size_extra = pc.col == Col::Size && folder_sizes;
            let (on, desc) = if size_extra {
                (extra_sort.is_some_and(|(c, _)| c == ExtraCol::FolderSize), extra_sort.is_some_and(|(_, d)| d))
            } else if let Some(k) = pc.col.sort_key() {
                (extra_sort.is_none() && self.settings.sort.key == k, self.settings.sort.descending)
            } else {
                (extra_sort.is_some_and(|(k, _)| Some(k) == pc.col.extra()), extra_sort.is_some_and(|(_, d)| d))
            };
            let label = if on { format!("{} {}", pc.col.label(), arrow(desc)) } else { pc.col.label().to_string() };
            let align = if pc.col.right_aligned() { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER };
            fit_text(&hp.with_clip_rect(vis), r, &label, align, 12.0, if on { th.text } else { th.text_weak });
            if resp.clicked() {
                if size_extra {
                    self.set_extra_sort(ExtraCol::FolderSize);
                } else if let Some(k) = pc.col.sort_key() {
                    self.set_sort(k);
                } else if let Some(x) = pc.col.extra() {
                    self.set_extra_sort(x);
                }
            }
            if resp.drag_started() {
                self.cols.dragging = Some(i);
            }
            if resp.drag_stopped() && dragging_me {
                if let Some(p) = ctx.pointer_latest_pos() {
                    moved = Some((i, p.x - x0));
                }
                self.cols.dragging = None;
            }
            let resp = if pc.col.extra().is_some() && !resp.dragged() { resp.on_hover_text("Worked out inside each folder. Click to sort; right-click for columns.") } else { resp };
            resp.context_menu(|ui| self.extra_cols_menu(ui));
        }
        // Edges: drag to resize, double-click to fit (after the cells, so
        // they're on top of both neighbours).
        let mut fit_col: Option<usize> = None;
        for (i, pc) in placed.iter().enumerate() {
            let r = cell_rect(pc);
            let er = Rect::from_center_size(pos2(r.right(), hr.center().y), vec2(8.0, HEADER_H)).intersect(hr);
            if er.width() < 1.0 {
                continue;
            }
            let h = ui.interact(er, egui::Id::new(("hdr-edge", pc.col)), Sense::click_and_drag()).on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
            if h.double_clicked() {
                fit_col = Some(i);
            } else if h.dragged() {
                let d = h.drag_delta().x;
                if d != 0.0 {
                    columns::resize(&mut self.settings.details_columns, i, pc.w + d);
                    self.save_soon();
                }
            }
        }
        // A header being dragged: show where it lands.
        if let Some(i) = self.cols.dragging {
            if let Some(p) = ctx.pointer_latest_pos() {
                let t = columns::drop_index(&placed, p.x - x0);
                if t != i {
                    let x = if t > i { x0 + placed[t].right() } else { x0 + placed[t].x };
                    hp.vline(x.clamp(hr.left() + 1.0, hr.right() - 1.0), hr.y_range(), Stroke::new(2.0_f32, th.accent));
                }
            }
            if !ctx.input(|i| i.pointer.any_down()) {
                self.cols.dragging = None;
            }
        }
        if let Some((i, x)) = moved {
            let t = columns::drop_index(&placed, x);
            if t != i {
                crate::settings::move_item(&mut self.settings.details_columns, i, t);
                self.save_soon();
            }
        }
        if let Some(i) = fit_col {
            let col = placed[i].col;
            let widest = self.widest_cell(ui, col, folder_sizes);
            let header = ui.fonts(|f| f.layout_no_wrap(format!("{} ↓", col.label()), FontId::proportional(12.0), th.text).size().x);
            columns::resize(&mut self.settings.details_columns, i, columns::fit_width(col, widest, header));
            self.save_soon();
        }
        ui.painter().hline(hr.x_range(), hr.bottom(), Stroke::new(1.0_f32, th.line));

        let n = self.tab_ref().visible.len();
        let total_h = n as f32 * ROW_H + 8.0;
        let mut sa = egui::ScrollArea::both().auto_shrink([false, false]).id_salt(("details", self.active));
        if let Some(vi) = self.tab().scroll_to.take() {
            let y = vi as f32 * ROW_H;
            let (off, vh) = self.scroll;
            if y < off {
                sa = sa.vertical_scroll_offset(y);
            } else if y + ROW_H > off + vh {
                sa = sa.vertical_scroll_offset(y + ROW_H - vh);
            }
        }
        let mut popup: Option<(PathBuf, Pos2)> = None;
        let out = sa.show_viewport(ui, |ui, viewport| {
            ui.set_height(total_h);
            ui.set_width(width);
            let origin = ui.max_rect().min;
            let content = Rect::from_min_size(origin, vec2(width, total_h.max(viewport.height())));
            let row = |vi: usize| Rect::from_min_size(pos2(0.0, vi as f32 * ROW_H), vec2(width, ROW_H));
            let bg = self.background(ui, ctx, content, &|band: Rect| (0..n).filter(|vi| row(*vi).intersects(band)).collect());
            let first = (viewport.min.y / ROW_H).floor().max(0.0) as usize;
            let last = (((viewport.max.y / ROW_H).ceil()) as usize + 1).min(n);
            let items: Vec<(usize, Entry)> = {
                let t = self.tab_ref();
                (first..last).filter_map(|vi| t.visible_entry(vi).map(|e| (vi, e.clone()))).collect()
            };
            let clip = ui.clip_rect();
            for (vi, e) in items {
                let r = Rect::from_min_size(origin + vec2(0.0, vi as f32 * ROW_H), vec2(width, ROW_H));
                let resp = ui.interact(r, egui::Id::new(("row", &e.path)), Sense::click_and_drag());
                self.item_response(ctx, &resp, vi, &e);
                let selected = self.tab_ref().selected.contains(&e.path);
                let drop_target = e.is_dir && resp.dnd_hover_payload::<DragFiles>().is_some();
                let p = ui.painter_at(r);
                if selected || drop_target {
                    p.rect_filled(r, CornerRadius::same(6), th.selected);
                } else if resp.hovered() {
                    p.rect_filled(r, CornerRadius::same(6), th.hover);
                } else if vi % 2 == 1 {
                    p.rect_filled(r, CornerRadius::same(6), th.hover.gamma_multiply(0.35));
                }
                let cut = self.clip.as_ref().is_some_and(|(paths, cut)| *cut && paths.contains(&e.path));
                for pc in &placed {
                    let cr = Rect::from_min_size(pos2(r.left() + pc.x, r.top()), vec2(pc.w, ROW_H));
                    if !cr.intersects(clip) {
                        continue;
                    }
                    let cp = p.with_clip_rect(cr);
                    match pc.col {
                        Col::Name => {
                            let ir = Rect::from_min_size(cr.min + vec2(8.0, 5.0), vec2(18.0, 18.0));
                            if e.is_dir {
                                icons::folder(&cp, ir, th.folder);
                            } else if let Some(tex) = (cfg!(windows) || matches!(e.kind, Kind::Image | Kind::Video)).then(|| self.thumbs.get(&e.path, e.modified, e.kind, &e.ext, e.cloud)).flatten() {
                                let s = tex.size_vec2();
                                let fr = fit(ir, s.x / s.y.max(1.0));
                                cp.image(tex.id(), fr, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                            } else {
                                icons::file(&cp, ir, e.kind, &e.ext, th.dark);
                            }
                            let col = if e.hidden || cut { th.text_faint } else { th.text };
                            let renaming = self.tab_ref().rename.as_ref().is_some_and(|x| x.path == e.path);
                            if renaming {
                                self.rename_field(ui, ctx, Rect::from_min_size(cr.min + vec2(32.0, 2.0), vec2((pc.w - 40.0).max(80.0), ROW_H - 4.0)), e.is_dir);
                            } else {
                                let name = display_name(&e, self.settings.show_extensions);
                                let tr = Rect::from_min_max(cr.min + vec2(26.0, 0.0), cr.max);
                                let mut tr = tr;
                                if let Some(from) = self.shelf_source(&e.path) {
                                    // On the right of the column, if the name leaves room.
                                    let g = ui.painter().layout_no_wrap(truncate(&from, 18), FontId::proportional(11.5), th.text_faint);
                                    let at = tr.right() - g.size().x - 10.0;
                                    if at > tr.left() + 120.0 {
                                        cp.galley(pos2(at, tr.center().y - g.size().y / 2.0), g, th.text_faint);
                                        tr.max.x = at - 4.0;
                                    }
                                }
                                fit_text(&cp, tr, &name, Align2::LEFT_CENTER, 13.0, col);
                            }
                        }
                        Col::Modified => fit_text(&cp, cr, &entries::human_time(e.modified), Align2::LEFT_CENTER, 12.5, th.text_weak),
                        Col::Created => fit_text(&cp, cr, &entries::human_time(e.created), Align2::LEFT_CENTER, 12.5, th.text_weak),
                        Col::Type => fit_text(&cp, cr, &entries::type_label(&e), Align2::LEFT_CENTER, 12.5, th.text_weak),
                        Col::Size => {
                            if !e.is_dir {
                                fit_text(&cp, cr, &human_size(e.size), Align2::RIGHT_CENTER, 12.5, th.text_weak);
                            } else if folder_sizes {
                                let txt = match self.folders.get(&e.path, e.modified) {
                                    Some(s) => s.size_label(),
                                    None => "…".into(),
                                };
                                fit_text(&cp, cr, &txt, Align2::RIGHT_CENTER, 12.5, th.text_faint);
                            }
                        }
                        c => {
                            if let Some(x) = c.extra() {
                                self.extra_cell(&cp, cr, &e, x);
                            }
                        }
                    }
                }
                if e.kind == Kind::Video && !e.cloud && resp.hovered() && self.hover.is_some() {
                    self.hover_wanted = Some(e.path.clone());
                    popup = Some((e.path.clone(), r.left_bottom() + vec2(40.0, 4.0)));
                }
                if resp.hovered() && !resp.dragged() && e.is_dir && self.settings.folder_peek {
                    if let Some(at) = ctx.pointer_latest_pos() {
                        self.want_peek(&e, at);
                    }
                } else if resp.hovered() && !resp.dragged() && (e.kind != Kind::Video || e.cloud) {
                    resp.on_hover_text_at_pointer(tooltip_text(&e, None));
                }
            }
            self.background_drop(ctx, &bg);
        });
        self.scroll = (out.state.offset.y, out.inner_rect.height());
        self.cols.hoff = out.state.offset.x;
        if let Some((p, at)) = popup {
            let at = ctx.pointer_latest_pos().map(|m| pos2(m.x + 18.0, at.y)).unwrap_or(at);
            self.hover_popup(ctx, &p, at);
        }
    }

    /// The widest cell of a column over the listing (up to a few thousand
    /// rows), for double-click-to-fit on a header edge.
    fn widest_cell(&mut self, ui: &egui::Ui, col: Col, folder_sizes: bool) -> f32 {
        if col == Col::TypeMix {
            return col.default_width() - 20.0;
        }
        let rows: Vec<Entry> = {
            let t = self.tab_ref();
            t.visible.iter().take(3000).filter_map(|&i| t.entries.get(i).cloned()).collect()
        };
        let mut widest = 0.0f32;
        for e in &rows {
            let (text, size, pad) = match col {
                Col::Name => (display_name(e, self.settings.show_extensions), 13.0, 34.0),
                Col::Modified => (entries::human_time(e.modified), 12.5, 0.0),
                Col::Created => (entries::human_time(e.created), 12.5, 0.0),
                Col::Type => (entries::type_label(e), 12.5, 0.0),
                Col::Size if !e.is_dir => (human_size(e.size), 12.5, 0.0),
                Col::Size if folder_sizes => (self.folders.get(&e.path, e.modified).map(|s| s.size_label()).unwrap_or_default(), 12.5, 0.0),
                Col::Size => continue,
                c => match c.extra().and_then(|x| self.extra_text(e, x)) {
                    Some(t) => (t, 12.5, 0.0),
                    None => continue,
                },
            };
            let w = ui.fonts(|f| f.layout_no_wrap(text, FontId::proportional(size), Color32::WHITE).size().x) + pad;
            widest = widest.max(w);
        }
        widest
    }

    /// A floating video preview (details view, largest files list).
    pub fn hover_popup(&mut self, ctx: &egui::Context, path: &Path, at: Pos2) {
        let w = 360.0;
        let h = w * 9.0 / 16.0;
        let ppp = ctx.pixels_per_point();
        self.hover_px = ((w * ppp) as i32, (h * ppp) as i32);
        let playing = self.hover.as_ref().is_some_and(|p| p.path.as_deref() == Some(path) && p.ready);
        if let Some(n) = preview::shift_wheel_notches(ctx) {
            if let Some(p) = self.hover.as_mut().filter(|p| p.path.as_deref() == Some(path)) {
                p.skim(n, self.now);
            }
        }
        let screen = ctx.screen_rect();
        let mut pos = at;
        if pos.y + h + 20.0 > screen.bottom() {
            pos.y = (at.y - h - 40.0).max(screen.top());
        }
        if pos.x + w > screen.right() {
            pos.x = screen.right() - w - 8.0;
        }
        let th = self.theme;
        let tex = self.hover_tex;
        let frac = self.hover.as_ref().and_then(Player::fraction);
        let (pos_s, dur) = self.hover.as_ref().map(|p| (p.position, p.duration)).unwrap_or_default();
        let muted = self.hover.as_ref().is_some_and(|p| p.muted);
        egui::Area::new(egui::Id::new("hover-popup")).order(egui::Order::Tooltip).fixed_pos(pos).interactable(false).show(ctx, |ui| {
            egui::Frame::new().fill(Color32::BLACK).corner_radius(10).stroke(Stroke::new(1.0_f32, th.line)).show(ui, |ui| {
                let (r, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
                match tex.filter(|_| playing) {
                    Some(t) => {
                        egui::Image::new((t, r.size())).corner_radius(10).paint_at(ui, r);
                    }
                    None => {
                        ui.painter().text(r.center(), Align2::CENTER_CENTER, "…", FontId::proportional(22.0), Color32::GRAY);
                    }
                }
                if let (true, Some(f)) = (playing, frac) {
                    let line = Rect::from_min_size(pos2(r.left(), r.bottom() - 3.0), vec2(r.width(), 3.0));
                    ui.painter().rect_filled(line, CornerRadius::ZERO, Color32::from_white_alpha(60));
                    ui.painter().rect_filled(Rect::from_min_size(line.min, vec2(line.width() * f as f32, 3.0)), CornerRadius::ZERO, th.accent);
                    ui.painter().text(r.left_bottom() + vec2(8.0, -12.0), Align2::LEFT_CENTER, format!("{} / {}{}", clock(pos_s), clock(dur), if muted { "   M for sound" } else { "" }), FontId::proportional(11.0), Color32::WHITE);
                }
            });
        });
    }

    // ------------------------------------------------------------ preview pane

    pub fn preview_pane(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let th = self.theme;
        while let Ok((p, text)) = self.text_rx.try_recv() {
            if let Some((_, t)) = self.text_preview.as_mut().filter(|(at, _)| *at == p) {
                *t = Some(text);
            }
        }
        while let Ok((p, img)) = self.img_rx.try_recv() {
            if self.image_preview.as_ref().is_some_and(|(q, _)| q == &p) {
                let tex = img.map(|i| ctx.load_texture(format!("preview:{}", p.display()), i, egui::TextureOptions::LINEAR));
                self.image_preview = Some((p, Some(tex)));
            }
        }
        // Counts come cached from the tab; only a single selection is cloned.
        let stats = self.tab_ref().selection_stats();
        let one: Option<Entry> = self.tab_ref().single_selected().cloned();
        if one.as_ref().is_none_or(|e| e.kind != Kind::Video) {
            if let Some(p) = &mut self.pane_player {
                p.stop();
            }
        }
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match stats.count {
            0 if self.settings.insights => self.insights(ui),
            0 => self.pane_folder(ui),
            1 if one.is_some() => self.pane_entry(ui, ctx, one.as_ref().unwrap()),
            n => {
                let (nfiles, bytes) = (stats.files, stats.bytes);
                ui.add_space(30.0);
                ui.vertical_centered(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(90.0, 80.0), Sense::hover());
                    icons::file(ui.painter(), Rect::from_center_size(r.center() + vec2(8.0, -6.0), vec2(48.0, 60.0)), Kind::Other, "", th.dark);
                    icons::file(ui.painter(), Rect::from_center_size(r.center(), vec2(48.0, 60.0)), Kind::Document, "", th.dark);
                    ui.add_space(8.0);
                    ui.label(RichText::new(format!("{n} items selected")).size(16.0).strong());
                    let dirs = n - nfiles;
                    let mut s = String::new();
                    if nfiles > 0 {
                        s = format!("{} file{} · {}", nfiles, if nfiles == 1 { "" } else { "s" }, human_size(bytes));
                    }
                    if dirs > 0 {
                        if !s.is_empty() {
                            s.push_str("  ·  ");
                        }
                        s.push_str(&format!("{dirs} folder{}", if dirs == 1 { "" } else { "s" }));
                    }
                    ui.label(RichText::new(s).color(th.text_weak));
                });
            }
        });
    }

    fn pane_folder(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        let Some(dir) = self.tab_ref().loc.folder().map(Path::to_path_buf) else {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| ui.label(RichText::new("Select an item to preview it").color(th.text_faint)));
            return;
        };
        ui.add_space(20.0);
        ui.vertical_centered(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(110.0, 90.0), Sense::hover());
            icons::folder(ui.painter(), r, th.folder);
            ui.add_space(6.0);
            ui.label(RichText::new(self.tab_ref().loc.title()).size(16.0).strong());
        });
        ui.add_space(10.0);
        let n = self.tab_ref().entries.len();
        let files: u64 = self.tab_ref().entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
        let mut rows = vec![("Items".to_string(), n.to_string()), ("Files here".to_string(), human_size(files))];
        if crate::space::scan::is_volume_root(&dir) {
            if let Some(d) = self.drives.iter().find(|d| d.mount == dir && d.total > 0) {
                rows.push(("Free".into(), format!("{} of {}", human_size(d.free), human_size(d.total))));
            }
        } else {
            let total = self.folder_size(&dir).map(human_size).unwrap_or_else(|| "working it out…".into());
            rows.push(("With subfolders".into(), total));
        }
        rows.push(("Location".into(), dir.display().to_string()));
        details_grid(ui, &th, &rows);
        ui.add_space(12.0);
        if ui.button("What's using space here").clicked() {
            self.actions.push(Action::Analyze(dir));
        }
    }

    /// Where a preview would be, for a file that's only in the cloud: the
    /// thumbnail if Windows has one cached (else the drawn icon) and a note.
    fn pane_online_only(&mut self, ui: &mut egui::Ui, e: &Entry) {
        let th = self.theme;
        if let Some(p) = self.pane_player.as_mut().filter(|p| p.path.is_some()) {
            p.stop();
        }
        // Once it's downloaded the preview is made afresh.
        self.image_preview.take_if(|(p, _)| *p == e.path);
        self.text_preview.take_if(|(p, _)| *p == e.path);
        ui.add_space(16.0);
        ui.vertical_centered(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(120.0, 110.0), Sense::hover());
            if let Some(tex) = self.thumbs.get(&e.path, e.modified, e.kind, &e.ext, true) {
                let s = tex.size_vec2();
                egui::Image::new((tex.id(), fit(r, s.x / s.y.max(1.0)).size())).paint_at(ui, fit(r, s.x / s.y.max(1.0)));
            } else {
                icons::file(ui.painter(), Rect::from_center_size(r.center(), vec2(80.0, 100.0)), e.kind, &e.ext, th.dark);
            }
            ui.add_space(8.0);
            ui.label(RichText::new(cloud::NOTE).size(15.0).color(th.text));
            ui.label(RichText::new(cloud::NOTE_MORE).size(14.0).color(th.text_weak));
        });
    }

    fn pane_entry(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, e: &Entry) {
        let th = self.theme;
        let w = ui.available_width();
        let now = self.now;
        // Whether the file is really here, checked on a worker (None: not
        // yet). Nothing below opens it before the answer is in.
        let known = if e.is_dir { Some(false) } else { self.pane_cloud.ask(&e.path, e.cloud, ctx) };
        let here = known == Some(false);
        let online = known.unwrap_or(e.cloud);
        match e.kind {
            _ if online => self.pane_online_only(ui, e),
            Kind::Video if self.pane_player.is_some() => {
                let h = w * 9.0 / 16.0;
                let ppp = ctx.pixels_per_point();
                self.pane_px = ((w * ppp) as i32, (h * ppp) as i32);
                let sound = !self.settings.hover_sound || true;
                let p = self.pane_player.as_mut().unwrap();
                if here && p.path.as_ref() != Some(&e.path) {
                    p.load(&e.path, now, sound, 10.0, true);
                }
                let (r, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
                ui.painter().rect_filled(r, CornerRadius::same(8), Color32::BLACK);
                if let Some(t) = self.pane_tex.filter(|_| p.ready && p.path.as_ref() == Some(&e.path)) {
                    egui::Image::new((t, r.size())).corner_radius(8).paint_at(ui, r);
                } else if p.failed {
                    ui.painter().text(r.center(), Align2::CENTER_CENTER, "Can't play this file", FontId::proportional(13.0), Color32::GRAY);
                }
                if p.paused && p.ready {
                    ui.painter().circle_filled(r.center(), 24.0, Color32::from_black_alpha(140));
                    icons::paint(ui.painter(), Rect::from_center_size(r.center() + vec2(2.0, 0.0), vec2(20.0, 20.0)), Icon::Play, Color32::WHITE);
                }
                if resp.clicked() {
                    p.toggle_pause();
                }
                if crate::clickguard::double_clicked(&resp, ("pane", &e.path)) {
                    self.actions.push(Action::Open(e.path.clone()));
                }
                if resp.hovered() {
                    if let Some(n) = preview::shift_wheel_notches(ctx) {
                        p.skim(n, now);
                    }
                }
                // Seek bar.
                ui.add_space(6.0);
                let (br, bresp) = ui.allocate_exact_size(vec2(w, 14.0), Sense::click_and_drag());
                let line = Rect::from_center_size(br.center(), vec2(w, if bresp.hovered() || bresp.dragged() { 6.0 } else { 4.0 }));
                ui.painter().rect_filled(line, CornerRadius::same(3), th.line);
                if let Some(f) = p.fraction() {
                    ui.painter().rect_filled(Rect::from_min_size(line.min, vec2(w * f as f32, line.height())), CornerRadius::same(3), th.accent);
                    ui.painter().circle_filled(pos2(line.left() + w * f as f32, line.center().y), 6.0, th.accent);
                }
                if bresp.clicked() || bresp.dragged() {
                    if let Some(pos) = bresp.interact_pointer_pos() {
                        let f = ((pos.x - br.left()) / w).clamp(0.0, 1.0) as f64;
                        p.seek_to(f, now, bresp.clicked() || bresp.drag_stopped());
                    }
                }
                ui.horizontal(|ui| {
                    if icons::button(ui, if p.paused { Icon::Play } else { Icon::Pause }, 28.0, false, true, "Play/pause (Space)").clicked() {
                        p.toggle_pause();
                    }
                    if icons::button(ui, if p.muted { Icon::SoundOff } else { Icon::SoundOn }, 28.0, false, true, "Sound").clicked() {
                        p.toggle_sound();
                    }
                    let mut v = p.volume;
                    if ui.add(egui::Slider::new(&mut v, 0.0..=100.0).show_value(false)).changed() {
                        p.set_volume(v);
                    }
                    ui.label(RichText::new(format!("{} / {}", clock(p.position), clock(p.duration))).color(th.text_weak).small());
                });
                ui.label(RichText::new("Shift+wheel over the video skims").color(th.text_faint).small());
            }
            Kind::Image => {
                if here && self.image_preview.as_ref().is_none_or(|(p, _)| p != &e.path) {
                    self.image_preview = Some((e.path.clone(), None));
                    let tx = self.img_tx.clone();
                    let p = e.path.clone();
                    let c = ctx.clone();
                    std::thread::spawn(move || {
                        let img = crate::thumbs::load_preview_image(&p, 1600);
                        let _ = tx.send((p, img));
                        c.request_repaint();
                    });
                }
                let tex = self.image_preview.as_ref().filter(|(p, _)| p == &e.path).and_then(|(_, t)| t.clone().flatten());
                match tex {
                    Some(t) => {
                        let s = t.size_vec2();
                        let h = (w * s.y / s.x.max(1.0)).min(w * 1.3);
                        let (r, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
                        let ir = fit(r, s.x / s.y.max(1.0));
                        egui::Image::new((t.id(), ir.size())).corner_radius(8).paint_at(ui, ir);
                        if crate::clickguard::double_clicked(&resp, ("pane", &e.path)) {
                            self.actions.push(Action::Open(e.path.clone()));
                        }
                        ui.label(RichText::new(format!("{} × {}", s.x as u32, s.y as u32)).color(th.text_faint).small());
                    }
                    None => no_picture(ui, &th, w, self.image_preview.as_ref().is_some_and(|(p, t)| p == &e.path && t.is_some())),
                }
            }
            _ if !e.is_dir && is_text(e) => {
                if here && self.text_preview.as_ref().is_none_or(|(p, _)| p != &e.path) {
                    let (p, tx, c) = (e.path.clone(), self.text_tx.clone(), ctx.clone());
                    let read = move || {
                        let text = read_head(&p, 48 * 1024);
                        let _ = tx.send((p, text));
                        c.request_repaint();
                    };
                    // No thread for it: asked again at the next frame.
                    self.text_preview = crate::saver::start("trees-text-preview", read).then(|| (e.path.clone(), None));
                }
                let text = self.text_preview.as_ref().filter(|(p, _)| p == &e.path).and_then(|(_, t)| t.clone()).unwrap_or_else(|| "Reading…".into());
                egui::Frame::new().fill(th.card).corner_radius(8).inner_margin(10).show(ui, |ui| {
                    ui.set_width(w - 20.0);
                    egui::ScrollArea::both().max_height(360.0).id_salt("text-preview").show(ui, |ui| {
                        ui.label(RichText::new(text).monospace().size(11.5).color(th.text));
                    });
                });
            }
            _ => {
                ui.add_space(16.0);
                ui.vertical_centered(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(120.0, 110.0), Sense::hover());
                    if e.is_dir {
                        icons::folder(ui.painter(), r, th.folder);
                    } else if let Some(tex) = self.thumbs.get(&e.path, e.modified, e.kind, &e.ext, e.cloud) {
                        let s = tex.size_vec2();
                        let ir = fit(r, s.x / s.y.max(1.0));
                        egui::Image::new((tex.id(), ir.size())).paint_at(ui, ir);
                    } else {
                        icons::file(ui.painter(), Rect::from_center_size(r.center(), vec2(80.0, 100.0)), e.kind, &e.ext, th.dark);
                    }
                });
            }
        }
        ui.add_space(10.0);
        ui.label(RichText::new(&e.name).size(15.5).strong().color(th.text));
        self.label_chips(ui, &th, e);
        ui.add_space(4.0);
        let mut rows = entry_rows(e);
        if e.is_dir {
            let s = self.folder_size(&e.path).map(human_size).unwrap_or_else(|| "working it out…".into());
            rows.insert(1, ("Size".into(), s));
        }
        if here && matches!(e.kind, Kind::Video | Kind::Audio) {
            if let Some(m) = self.media_info(&e.path).cloned() {
                rows.extend(media_rows(&m));
            }
        }
        details_grid(ui, &th, &rows);
        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Open").clicked() {
                self.actions.push(Action::Open(e.path.clone()));
            }
            if e.kind == Kind::Video && self.scrub.is_some() && ui.button("Open in scrub").clicked() {
                self.actions.push(Action::OpenInScrub(e.path.clone()));
            }
            if !e.is_dir && cfg!(windows) && ui.button("Open with…").clicked() {
                self.actions.push(Action::OpenWith(e.path.clone()));
            }
            if ui.button("Copy path").clicked() {
                self.actions.push(Action::CopyPath(vec![e.path.clone()]));
            }
            if ui.button("Ask Claude").on_hover_text("Open a Claude chat about this, already told what it is").clicked() {
                self.actions.push(Action::AskClaude(vec![e.path.clone()]));
            }
        });
        // A file the space scan found copies of: say where the others are.
        if !e.is_dir {
            if let Some(d) = self.space.dupe_of(&e.path) {
                ui.add_space(12.0);
                ui.label(RichText::new(format!("{} more {} of this file", d.paths.len() - 1, if d.paths.len() == 2 { "copy" } else { "copies" })).strong().color(th.text));
                for p in d.paths.iter().filter(|p| **p != e.path).take(8) {
                    let shown = p.parent().map(|x| x.display().to_string()).unwrap_or_default();
                    if ui.add(egui::Label::new(RichText::new(shown).color(th.accent).small()).sense(Sense::click()).truncate()).on_hover_text(p.display().to_string()).clicked() {
                        self.actions.push(Action::Reveal(p.clone()));
                    }
                }
                if ui.button("Show all copies").clicked() {
                    self.actions.push(Action::ShowFiles { title: format!("copies of {}", d.name), paths: d.paths.clone() });
                }
            }
        }
    }

    // ------------------------------------------------------------ info card

    pub fn info_card(&mut self, ctx: &egui::Context) {
        let Some(card) = self.info.take() else { return };
        let th = self.theme;
        let e = card.entry.clone();
        let mut rows = entry_rows(&e);
        if e.is_dir {
            let s = self.folder_size(&e.path).map(human_size).unwrap_or_else(|| "working it out…".into());
            rows.insert(1, ("Size".into(), s));
        }
        if !e.cloud && matches!(e.kind, Kind::Video | Kind::Audio) {
            match self.media_info(&e.path).cloned() {
                Some(m) => rows.extend(media_rows(&m)),
                None if self.hover.is_some() => rows.push(("Media".into(), "reading…".into())),
                None => {}
            }
        }
        let screen = ctx.screen_rect();
        let w = 340.0;
        let pos = pos2(card.pos.x.min(screen.right() - w - 10.0), card.pos.y.min(screen.bottom() - 380.0).max(screen.top() + 10.0));
        let mut keep = true;
        let area = egui::Area::new(egui::Id::new("info-card")).order(egui::Order::Foreground).fixed_pos(pos).show(ctx, |ui| {
            egui::Frame::popup(&ctx.style()).fill(th.card).corner_radius(12).inner_margin(16).show(ui, |ui| {
                ui.set_width(w);
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(44.0, 44.0), Sense::hover());
                    if e.is_dir {
                        icons::folder(ui.painter(), r, th.folder);
                    } else if let Some(tex) = self.thumbs.get(&e.path, e.modified, e.kind, &e.ext, e.cloud) {
                        let s = tex.size_vec2();
                        let ir = fit(r, s.x / s.y.max(1.0));
                        egui::Image::new((tex.id(), ir.size())).corner_radius(4).paint_at(ui, ir);
                    } else {
                        icons::file(ui.painter(), r.shrink(4.0), e.kind, &e.ext, th.dark);
                    }
                    ui.vertical(|ui| {
                        ui.label(RichText::new(truncate(&e.name, 40)).strong().size(14.0).color(th.text));
                        ui.label(RichText::new(entries::type_label(&e)).color(th.text_weak).small());
                    });
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        if icons::button(ui, Icon::Close, 22.0, false, true, "").clicked() {
                            keep = false;
                        }
                    });
                });
                ui.add_space(8.0);
                details_grid(ui, &th, &rows);
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Open").clicked() {
                        self.actions.push(Action::Open(e.path.clone()));
                        keep = false;
                    }
                    if ui.button("Copy path").clicked() {
                        self.actions.push(Action::CopyPath(vec![e.path.clone()]));
                    }
                    if ui.button("Ask Claude").clicked() {
                        self.actions.push(Action::AskClaude(vec![e.path.clone()]));
                        keep = false;
                    }
                    if e.kind == Kind::Video && self.scrub.is_some() && ui.button("Open in scrub").clicked() {
                        self.actions.push(Action::OpenInScrub(e.path.clone()));
                        keep = false;
                    }
                    if cfg!(windows) && ui.button("Properties").clicked() {
                        self.actions.push(Action::Properties(vec![e.path.clone()]));
                        keep = false;
                    }
                });
            });
        });
        let clicked_outside = ctx.input(|i| i.pointer.any_pressed()) && ctx.pointer_latest_pos().is_some_and(|p| !area.response.rect.contains(p));
        if keep && !clicked_outside && !ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.info = Some(InfoCard { entry: card.entry, pos: card.pos });
        }
    }

    // ------------------------------------------------------------ trees' right-click menu

    /// trees' own right-click menu (BUGS-wed #6): drawn in the current theme
    /// (light, dark, skins, egg themes), in the order and with the items set
    /// in View → Right-click menu…, and "More options" for Windows' menu.
    /// Also what shows where Windows' menu can't (items from several
    /// folders, too many items, not Windows).
    pub fn fallback_menu(&mut self, ctx: &egui::Context) {
        use crate::ctxmenu::{Ctx, Item, Row};
        let Some(TreesMenu { paths, pos, first_dir }) = self.fallback.clone() else { return };
        let th = self.theme;
        let mut close = false;
        let mut out: Vec<Action> = Vec::new();
        let dir = self.tab_ref().loc.folder().map(Path::to_path_buf);
        // On a shelf: its save folder.
        let into = self.target_dir();
        let on_shelf = self.tab_ref().loc.shelf().cloned();
        let shelves: Vec<(u64, String)> = self.settings.shelves.iter().map(|s| (s.id, s.name.clone())).collect();
        let first = paths.first().cloned();
        let c = Ctx {
            n: paths.len(),
            first_dir,
            first_video: first.as_ref().is_some_and(|p| entries::kind_of(&entries::ext_of(&p.to_string_lossy()), false) == Kind::Video),
            scrub: self.scrub.is_some(),
            windows: cfg!(windows),
            native_ok: crate::shell::native_menu_ok(&paths),
        };
        let rows = if paths.is_empty() { Vec::new() } else { self.settings.menu.layout(&c) };
        let (share_on, devices) = if rows.contains(&Row::Item(Item::SendTo)) { (self.settings.share_on, crate::share::devices()) } else { (false, Vec::new()) };
        let pinned_here = first.as_ref().is_some_and(|p| self.settings.pinned.contains(p));
        let has_clip = self.clip.is_some() || crate::shell::clipboard_has_files();
        let verbs = self.settings.menu.verbs.clone();
        // The open "Send to" submenu (clicks there aren't "outside").
        let mut sub_rect: Option<egui::Rect> = None;
        let mut customize = false;
        let mut changed = false;
        let max_h = (ctx.screen_rect().height() - 24.0).max(120.0);
        let frame = egui::Frame::menu(&ctx.style()).fill(th.card).stroke(Stroke::new(1.0_f32, th.line)).corner_radius(8).inner_margin(egui::Margin::symmetric(4, 5));
        let area = egui::Area::new(egui::Id::new("fallback-menu")).order(egui::Order::Foreground).fixed_pos(pos).constrain(true).show(ctx, |ui| {
            frame.show(ui, |ui| {
                egui::ScrollArea::vertical().max_height(max_h).auto_shrink([true, true]).show(ui, |ui| {
                    // A fixed width: an Area's room is the whole screen, so
                    // "as wide as available" would be the screen.
                    const W: f32 = 320.0;
                    ui.set_min_width(W);
                    ui.set_max_width(W);
                    menu_row_style(ui);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.spacing_mut().button_padding = vec2(10.0, 4.0);
                    let row = |ui: &mut egui::Ui, label: &str, shortcut: &str, color: Color32, enabled: bool| -> bool {
                        menu_row(ui, &th, W, label, shortcut, if enabled { color } else { th.text_faint }, enabled).clicked()
                    };
                    let sep = |ui: &mut egui::Ui| {
                        ui.add_space(2.0);
                        let (r, _) = ui.allocate_exact_size(vec2(W, 1.0), Sense::hover());
                        ui.painter().rect_filled(r.shrink2(vec2(6.0, 0.0)), 0.0, th.line);
                        ui.add_space(2.0);
                    };
                    if paths.is_empty() {
                        // The folder's empty space.
                        let mut pick = |ui: &mut egui::Ui, label: &str, key: &str, a: Option<Action>| {
                            let on = a.is_some();
                            if row(ui, label, key, th.text, on) {
                                out.extend(a);
                                close = true;
                            }
                        };
                        pick(ui, "Paste", "Ctrl+V", into.as_ref().filter(|_| has_clip).map(|_| Action::Paste));
                        pick(ui, "New folder", "Ctrl+Shift+N", into.as_ref().map(|_| Action::NewFolder));
                        pick(ui, "New text document", "", into.as_ref().map(|_| Action::NewTextFile));
                        sep(ui);
                        pick(ui, "Open terminal here", "", dir.clone().map(Action::Terminal));
                        pick(ui, "What's using space here", "", dir.clone().map(Action::Analyze));
                        sep(ui);
                        pick(ui, "Info", "", dir.clone().map(Action::Info));
                        if cfg!(windows) {
                            pick(ui, "Properties", "", dir.clone().map(|d| Action::Properties(vec![d])));
                            pick(ui, "More options (Windows menu)", "Shift+right-click", dir.as_ref().map(|_| Action::BackgroundNative { extended: false }));
                        }
                    } else if let Some(first) = &first {
                        for r in &rows {
                            match r {
                                Row::Separator => sep(ui),
                                Row::Verb(v) => {
                                    let Some(pv) = verbs.get(*v) else { continue };
                                    let label = if pv.label.is_empty() { &pv.verb } else { &pv.label };
                                    if row(ui, label, "", th.text, true) {
                                        out.push(Action::ShellVerb { paths: paths.to_vec(), verb: pv.verb.clone() });
                                        close = true;
                                    }
                                }
                                Row::Item(Item::SendTo) => {
                                    let b = egui::Button::new(Item::SendTo.label()).shortcut_text(RichText::new("›").color(th.text_faint)).min_size(vec2(W, 26.0));
                                    let resp = egui::menu::menu_custom_button(ui, b, |ui| {
                                        if !share_on {
                                            ui.add_enabled(false, egui::Button::new("Turn on Tools → Share on home network"));
                                        } else if devices.is_empty() {
                                            ui.add_enabled(false, egui::Button::new("No other trees found yet"));
                                        }
                                        for d in &devices {
                                            if ui.button(&d.name).clicked() {
                                                out.push(Action::SendTo { path: first.clone(), device: d.id.clone() });
                                                close = true;
                                            }
                                        }
                                        sub_rect = Some(ui.min_rect().expand(8.0));
                                    });
                                    let _ = resp;
                                }
                                Row::Item(Item::Shelf) => {
                                    // Off this one, for what was put here by hand.
                                    if let Some(s) = on_shelf.as_ref().filter(|s| paths.iter().any(|p| s.has_file(p) || s.holds(p))) {
                                        if row(ui, &format!("Take off {}", truncate(&s.name, 24)), "", th.text, true) {
                                            out.push(Action::TakeOffShelf { shelf: s.id, paths: paths.to_vec() });
                                            close = true;
                                        }
                                    }
                                    let b = egui::Button::new(Item::Shelf.label()).shortcut_text(RichText::new("›").color(th.text_faint)).min_size(vec2(W, 26.0));
                                    egui::menu::menu_custom_button(ui, b, |ui| {
                                        egui::ScrollArea::vertical().max_height((max_h * 0.6).max(120.0)).show(ui, |ui| {
                                            for (id, name) in shelves.iter().filter(|(id, _)| on_shelf.as_ref().is_none_or(|s| s.id != *id)) {
                                                if ui.button(truncate(name, 32)).clicked() {
                                                    out.push(Action::PutOnShelf { shelf: Some(*id), paths: paths.to_vec() });
                                                    close = true;
                                                }
                                            }
                                            if ui.button("New shelf").clicked() {
                                                out.push(Action::PutOnShelf { shelf: None, paths: paths.to_vec() });
                                                close = true;
                                            }
                                        });
                                        sub_rect = Some(ui.min_rect().expand(8.0));
                                    });
                                }
                                Row::Item(i) => {
                                    let label = match i {
                                        Item::Pin if pinned_here => "Unpin from sidebar",
                                        _ => i.label(),
                                    };
                                    let color = if *i == Item::DeleteForever { th.danger } else { th.text };
                                    if row(ui, label, i.shortcut(), color, true) {
                                        close = true;
                                        // These three act on the selection: never on
                                        // another one than the menu was opened for
                                        // (Ctrl+Tab with the menu up).
                                        if matches!(i, Item::Cut | Item::Copy | Item::MoreOptions) && !same_items(&paths, &self.tab_ref().selected_paths()) {
                                            changed = true;
                                            continue;
                                        }
                                        let f = first.clone();
                                        out.push(match i {
                                            Item::Open => Action::Open(f),
                                            Item::OpenNewTab => Action::OpenNewTab(f),
                                            Item::OpenInScrub => Action::OpenInScrub(f),
                                            Item::OpenWith => Action::OpenWith(f),
                                            Item::AskClaude => Action::AskClaude(paths.to_vec()),
                                            Item::Tags => Action::TagPicker { paths: paths.to_vec(), pos: None },
                                            Item::TreeMap => Action::TreeMap(f),
                                            Item::Subtree => Action::Subtree(f),
                                            Item::Analyze => Action::Analyze(f),
                                            Item::Compress => Action::Compress(paths.to_vec()),
                                            Item::ShareLink => Action::ShareLink(f),
                                            Item::SendTo | Item::Shelf => continue,
                                            Item::Terminal => Action::Terminal(f),
                                            Item::Pin if pinned_here => Action::Unpin(f),
                                            Item::Pin => Action::Pin(f),
                                            Item::Cut => Action::Cut,
                                            Item::Copy => Action::Copy,
                                            Item::CopyPath => Action::CopyPath(paths.to_vec()),
                                            Item::Rename => Action::Rename(f),
                                            Item::Recycle => Action::Recycle(paths.to_vec()),
                                            Item::DeleteForever => Action::DeleteForever(paths.to_vec()),
                                            Item::Properties => Action::Properties(paths.to_vec()),
                                            Item::Info => Action::Info(f),
                                            Item::MoreOptions => Action::NativeMenu { extended: false, ours: false },
                                        });
                                    }
                                }
                            }
                        }
                        sep(ui);
                        if row(ui, "Customize this menu…", "", th.text_weak, true) {
                            customize = true;
                            close = true;
                        }
                    }
                });
            });
        });
        self.actions.extend(out);
        if changed {
            self.toast("The selection changed. Open the menu again.");
        }
        if customize {
            self.menu_prefs_open = true;
        }
        let outside = ctx.input(|i| i.pointer.any_pressed()) && ctx.pointer_latest_pos().is_some_and(|p| !area.response.rect.contains(p) && !sub_rect.is_some_and(|r| r.contains(p)));
        if close || outside || ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.fallback = None;
        }
    }
}

// ------------------------------------------------------------ helpers

/// Menu rows: no fill at rest, a fill under the mouse. (Not `frame(false)`,
/// which paints neither.)
fn menu_row_style(ui: &mut egui::Ui) {
    ui.visuals_mut().widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
}

fn menu_row(ui: &mut egui::Ui, th: &crate::theme::Theme, w: f32, label: &str, shortcut: &str, color: Color32, enabled: bool) -> egui::Response {
    let b = egui::Button::new(RichText::new(label).color(color)).shortcut_text(RichText::new(shortcut).color(th.text_faint)).min_size(vec2(w, 26.0));
    ui.add_enabled(enabled, b)
}

/// The largest rect of aspect `ar` (w/h) centered in `r`.
/// The same files, in any order.
fn same_items(a: &[PathBuf], b: &[PathBuf]) -> bool {
    a.len() == b.len() && {
        let have: std::collections::HashSet<&PathBuf> = a.iter().collect();
        b.iter().all(|p| have.contains(p))
    }
}

pub fn fit(r: Rect, ar: f32) -> Rect {
    let ar = if ar.is_finite() && ar > 0.0 { ar } else { 1.0 };
    let (w, h) = if r.width() / r.height() > ar { (r.height() * ar, r.height()) } else { (r.width(), r.width() / ar) };
    Rect::from_center_size(r.center(), vec2(w, h))
}

fn display_name(e: &Entry, show_ext: bool) -> String {
    if show_ext || e.is_dir || e.ext.is_empty() {
        return e.name.clone();
    }
    match e.name.rfind('.') {
        Some(i) if i > 0 => e.name[..i].to_string(),
        _ => e.name.clone(),
    }
}

/// One line of text in a details cell, cut with "…" by width when it
/// doesn't fit (8 points in from the left, or 10 from the right).
fn fit_text(p: &egui::Painter, cell: Rect, text: &str, align: Align2, size: f32, color: Color32) {
    let right = align == Align2::RIGHT_CENTER;
    let room = (cell.width() - if right { 18.0 } else { 16.0 }).max(8.0);
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), FontId::proportional(size), color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(room);
    let g = p.layout_job(job);
    let x = if right { cell.right() - 10.0 - g.size().x } else { cell.left() + 8.0 };
    p.galley(pos2(x, cell.center().y - g.size().y / 2.0), g, color);
}

fn tooltip_text(e: &Entry, duration: Option<f64>) -> String {
    let mut s = format!("{}\nType: {}", e.name, entries::type_label(e));
    if !e.is_dir {
        s.push_str(&format!("\nSize: {}", human_size(e.size)));
    }
    if let Some(d) = duration {
        s.push_str(&format!("\nLength: {}", clock(d)));
    }
    s.push_str(&format!("\nDate modified: {}", entries::full_time(e.modified)));
    if e.cloud {
        s.push_str(&format!("\n{}: {}", cloud::NOTE, cloud::NOTE_MORE));
    }
    s
}

fn is_text(e: &Entry) -> bool {
    (entries::TEXT_EXT.contains(&e.ext.as_str()) || e.kind == Kind::Code) && e.size < 20 * 1024 * 1024
}

fn read_head(p: &Path, max: usize) -> String {
    use std::io::Read;
    let mut buf = vec![0u8; max];
    let Ok(n) = std::fs::File::open(p).and_then(|mut f| f.read(&mut buf)) else { return "(couldn't be read)".into() }; // on a thread
    buf.truncate(n);
    if buf.iter().take(4096).filter(|b| **b == 0).count() > 2 {
        return "(binary file)".into();
    }
    let mut s = String::from_utf8_lossy(&buf).into_owned();
    if n == max {
        s.push_str("\n…");
    }
    s
}

pub fn entry_rows(e: &Entry) -> Vec<(String, String)> {
    let mut v = vec![("Type".to_string(), entries::type_label(e))];
    if !e.is_dir {
        v.push(("Size".into(), format!("{} ({} bytes)", human_size(e.size), group_digits(e.size))));
    }
    v.push(("Modified".into(), entries::full_time(e.modified)));
    if e.created.is_some() {
        v.push(("Created".into(), entries::full_time(e.created)));
    }
    if let Some(parent) = e.path.parent() {
        v.push(("Location".into(), parent.display().to_string()));
    }
    let mut attrs = Vec::new();
    if e.hidden {
        attrs.push("hidden");
    }
    if e.readonly {
        attrs.push("read-only");
    }
    if e.is_link {
        attrs.push("link");
    }
    if e.cloud {
        attrs.push("online only");
    }
    if !attrs.is_empty() {
        v.push(("Attributes".into(), attrs.join(", ")));
    }
    v
}

pub fn media_rows(m: &MediaInfo) -> Vec<(String, String)> {
    let mut v = Vec::new();
    if let Some(d) = m.duration {
        v.push(("Length".to_string(), clock(d)));
    }
    if let (Some(w), Some(h)) = (m.width, m.height) {
        let label = match h.max(w * 9 / 16) {
            x if x >= 2000 => " (4K)",
            x if x >= 1400 => " (1440p)",
            x if x >= 1000 => " (1080p)",
            x if x >= 700 => " (720p)",
            _ => "",
        };
        v.push(("Resolution".into(), format!("{w} × {h}{label}")));
    }
    if let Some(f) = m.fps {
        v.push(("Frame rate".into(), format!("{f:.3}").trim_end_matches('0').trim_end_matches('.').to_string() + " fps"));
    }
    if let Some(c) = &m.video_codec {
        v.push(("Video".into(), c.clone()));
    }
    if let Some(h) = &m.hdr {
        v.push(("HDR".into(), h.clone()));
    }
    if let Some(c) = &m.audio_codec {
        let mut s = c.clone();
        if let Some(ch) = &m.channels {
            s.push_str(&format!(", {ch}"));
        }
        if let Some(r) = m.sample_rate {
            s.push_str(&format!(", {} kHz", r as f64 / 1000.0));
        }
        v.push(("Audio".into(), s));
    }
    if m.audio_tracks.len() > 1 {
        v.push(("Audio tracks".into(), m.audio_tracks.join(", ")));
    }
    if !m.sub_tracks.is_empty() {
        v.push(("Subtitles".into(), m.sub_tracks.join(", ")));
    }
    if let Some(b) = m.bitrate {
        v.push(("Bitrate".into(), format!("{:.1} Mb/s", b / 1_000_000.0)));
    }
    if let Some(t) = &m.title {
        v.push(("Title".into(), t.clone()));
    }
    if let Some(c) = &m.container {
        v.push(("Container".into(), c.clone()));
    }
    v
}

fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn details_grid(ui: &mut egui::Ui, th: &crate::theme::Theme, rows: &[(String, String)]) {
    egui::Grid::new(ui.next_auto_id()).num_columns(2).spacing(vec2(12.0, 5.0)).show(ui, |ui| {
        for (k, v) in rows {
            ui.label(RichText::new(k).color(th.text_faint).small());
            ui.add(egui::Label::new(RichText::new(v).color(th.text).small()).wrap());
            ui.end_row();
        }
    });
}

pub fn centered_note(ui: &mut egui::Ui, th: &crate::theme::Theme, title: &str, body: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() * 0.3);
        ui.label(RichText::new(title).size(16.0).color(th.text_weak));
        if !body.is_empty() {
            ui.add_space(4.0);
            ui.label(RichText::new(body).color(th.text_faint));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_preview_says_when_there_is_none() {
        let d = std::env::temp_dir().join(format!("trees-readhead-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.txt"), "hello").unwrap();
        std::fs::write(d.join("b.txt"), [0u8; 9]).unwrap();
        let read = |n: &str, max| read_head(&d.join(n), max);
        assert_eq!((read("a.txt", 9).as_str(), read("a.txt", 2).as_str()), ("hello", "he\n…"));
        assert_eq!((read("b.txt", 9).as_str(), read("gone.txt", 9).as_str()), ("(binary file)", "(couldn't be read)"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_picture_that_cant_be_shown_says_so() {
        let ctx = egui::Context::default();
        let said = |looked: bool| {
            let out = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| no_picture(ui, &crate::theme::Theme::dark(), 200.0, looked));
            });
            out.shapes.iter().filter_map(|s| if let egui::Shape::Text(t) = &s.shape { Some(t.galley.text().to_string()) } else { None }).collect::<String>()
        };
        assert_eq!(said(true), "Couldn't show this picture");
        assert_eq!(said(false), "", "still being read");
    }

    #[test]
    fn fit_keeps_aspect() {
        let r = Rect::from_min_size(pos2(0.0, 0.0), vec2(160.0, 90.0));
        let f = fit(r, 1.0);
        assert_eq!(f.size(), vec2(90.0, 90.0));
        let f = fit(r, 4.0);
        assert_eq!(f.size(), vec2(160.0, 40.0));
        assert!(fit(r, f32::NAN).width() > 0.0);
    }

    #[test]
    fn digits_grouped() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(1234567), "1,234,567");
        assert_eq!(group_digits(123), "123");
    }

    #[test]
    fn a_menu_row_lights_up_under_the_mouse_in_every_theme() {
        for th in crate::theme::Theme::all() {
            let ctx = egui::Context::default();
            th.apply(&ctx);
            // What's painted behind a row's text.
            let fill = |mouse: Pos2, enabled: bool| {
                let mut shapes = Vec::new();
                for _ in 0..3 {
                    let input = egui::RawInput { events: vec![egui::Event::PointerMoved(mouse)], ..Default::default() };
                    let out = ctx.run(input, |ctx| {
                        egui::Area::new(egui::Id::new("m")).fixed_pos(pos2(0.0, 0.0)).show(ctx, |ui| {
                            menu_row_style(ui);
                            menu_row(ui, &th, 320.0, "Copy path", "Ctrl+Shift+C", th.text, enabled);
                        });
                    });
                    shapes = out.shapes;
                }
                shapes.iter().find_map(|s| match &s.shape {
                    egui::Shape::Rect(r) if r.fill != Color32::TRANSPARENT => Some((r.fill, r.rect.width())),
                    _ => None,
                })
            };
            assert_eq!(fill(pos2(700.0, 500.0), true), None, "{}: at rest", th.name);
            let (lit, w) = fill(pos2(200.0, 12.0), true).unwrap_or_else(|| panic!("{}: no highlight", th.name));
            assert!(w >= 318.0, "{}: the whole row, not {w}", th.name);
            let far: i32 = lit.to_array().iter().zip(th.card.to_array()).map(|(a, b)| (*a as i32 - b as i32).abs()).sum();
            assert!(far >= 20, "{}: {lit:?} on {:?} is too faint", th.name, th.card);
            assert_eq!(fill(pos2(200.0, 12.0), false), None, "{}: a greyed row", th.name);
        }
    }
}
