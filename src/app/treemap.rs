//! The tree map (right-click a folder → Tree map): the folder as a
//! flowchart. Folders and files are cards joined by lines as thick as what
//! flows through them (size or file count), colored by the type of file
//! that fills them; lines curved, or org-chart style with rounded or sharp
//! corners. Click a folder to open or close it; "+K more" opens into a list
//! card whose rows can be made cards; double-click to go into a folder, the
//! path at the top to go back out; drag to pan, Ctrl+wheel to zoom. Across,
//! down (a hanging tree in columns), or Auto. Sizes follow the window. The
//! panel on the right shows the selected card with what can be done about
//! it: open, show, estimate compression, recycle (asks first; Undo works).
//!
//! The data is the space scan's size tree: an existing scan that covers the
//! folder when there is one, else the folder is scanned (and that scan is
//! kept for the space screens too). Also here: compression estimates
//! (`compress.rs`) as a card and as a small window.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use std::collections::{HashMap, HashSet};

use eframe::egui::{self, pos2, vec2, Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke};

use super::*;
use crate::agentcopy;
use crate::compress;
use crate::folderinfo;
use crate::space::scan::{self, ScanJob, ScanResult};
use crate::space::view::SpaceState;
use crate::settings::{Lines, Orient};
use crate::treemap::{self as tmap, MixCache, KINDS};

/// The most cards laid out, and the smallest scale a fit uses (below it
/// text would be too small; pan instead).
const MAX_CARDS: usize = 2500;
const MIN_FIT: f32 = 1.0;

#[derive(Default)]
pub struct TreeMapUi {
    /// The folder the map was opened on.
    pub root: Option<PathBuf>,
    /// Zoomed into: names below `root`.
    pub zoom: Vec<String>,
    /// The selected block: names below `root` (None: the zoomed folder).
    pub sel: Option<Vec<String>>,
    pub by_count: bool,
    /// Our own scan, when no space scan covers the folder.
    pub job: Option<Arc<ScanJob>>,
    /// A saved scan being read.
    loading: Option<crate::space::view::Loading>,
    pub failed: bool,
    pub mixes: MixCache,
    /// The card a right-click menu is open for.
    pub menu: Option<Vec<String>>,
    /// Folders opened or closed by hand (names below `root`).
    pub open: HashMap<Vec<String>, bool>,
    /// Children made cards from a list, folders whose "+K more" is open as
    /// a list, and how far each list is scrolled (world points).
    pub promoted: HashSet<Vec<String>>,
    pub listed: HashSet<Vec<String>>,
    pub list_scroll: HashMap<Vec<String>, f32>,
    /// The map's size the layout uses, and a new size waiting to settle
    /// (a resize re-lays out once it stops, not every frame).
    pub settled: Option<egui::Vec2>,
    pub pending: Option<(egui::Vec2, f64)>,
    /// Panned or zoomed by hand since the last fit (a resize then keeps the view).
    pub moved: bool,
    /// The view: offset in points and scale.
    pub pan: egui::Vec2,
    pub scale: f32,
    /// Fit the chart into view on the next frame.
    pub need_fit: bool,
    /// Being dragged right now (Auto doesn't change direction meanwhile).
    pub panning: bool,
    /// Auto direction: what it was worked out for, and what it picked.
    pub auto_key: Option<(Vec<String>, i32, i32)>,
    pub auto_vertical: Option<bool>,
    pub last_vertical: Option<bool>,
}

impl TreeMapUi {
    pub fn open(&mut self, p: PathBuf) {
        if self.root.as_ref() != Some(&p) {
            if let Some(j) = self.job.take() {
                j.cancel.store(true, Ordering::Relaxed);
            }
            *self = TreeMapUi { by_count: self.by_count, ..TreeMapUi::default() };
            self.root = Some(p);
            self.need_fit = true;
        }
    }

    /// Paths that are gone leave every scan tree (and the selection).
    pub fn forget(&mut self, paths: &[PathBuf], to_bin: bool, space: &mut SpaceState) {
        for p in paths {
            space.removed(p, to_bin);
            for r in space.cache.values_mut() {
                if let Ok(rel) = p.strip_prefix(&r.root) {
                    let names = names_of(rel);
                    Arc::make_mut(r).tree.remove(&names);
                }
            }
            if let Some(root) = &self.root {
                if let Ok(rel) = p.strip_prefix(root) {
                    let names = names_of(rel);
                    if self.sel.as_ref().is_some_and(|s| s.starts_with(&names)) {
                        self.sel = None;
                    }
                    if self.zoom.starts_with(&names) && !names.is_empty() {
                        self.zoom.truncate(names.len() - 1);
                        self.need_fit = true;
                    }
                }
            }
        }
        self.mixes.clear();
    }
}

fn names_of(rel: &Path) -> Vec<String> {
    rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect()
}

/// A scan holding `root`, and the names from that scan's root down to it.
fn covering<'a>(space: &'a SpaceState, root: &Path) -> Option<(&'a ScanResult, Vec<String>)> {
    for r in space.result.iter().chain(space.cache.values()) {
        let Ok(rel) = root.strip_prefix(&r.root) else { continue };
        let names = names_of(rel);
        if r.tree.at(&names).is_some_and(|n| n.is_dir && !n.denied) {
            return Some((&**r, names));
        }
    }
    None
}

fn blend(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

fn kind_name(k: crate::entries::Kind) -> &'static str {
    folderinfo::kind_label(k)
}

/// The selected block, copied out of the scan for the side panel.
struct SelInfo {
    full: PathBuf,
    name: String,
    size: u64,
    files: u64,
    newest: i64,
    is_dir: bool,
    /// A real file or folder (not "N smaller files", not the unreadable part).
    real: bool,
    /// Percent of its folder.
    share: Option<f64>,
    mix: tmap::Mix,
    /// Biggest children: (name, bytes, files, folder, lumped small files).
    kids: Vec<(String, u64, u64, bool, bool)>,
    junk_reason: Option<String>,
    junk_inside: usize,
    dupe: bool,
    /// The folder the map is zoomed to (can't be recycled from here).
    top: bool,
}

/// What a click or the menu asked for.
enum Ev {
    /// Go into a folder (it becomes the map's root).
    Zoom(Vec<String>),
    Select(Vec<String>),
    /// Open or close a folder's children (and select it): (names, open now).
    Toggle(Vec<String>, bool),
    /// Open or fold a folder's "+K more" list.
    List(Vec<String>, bool),
    /// Make a listed child a card of its own (and select it).
    Promote(Vec<String>),
    Open(PathBuf),
    Reveal(PathBuf),
    Recycle(PathBuf, u64),
    Subtree(PathBuf),
    Ask(PathBuf),
    Estimate(PathBuf),
}

impl App {
    pub fn tree_map_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let th = self.theme;
        let Some(root) = self.tm.root.clone() else {
            self.tab().view = TabView::Files;
            return;
        };
        // Our own scan: pick it up when it's done.
        if let Some(j) = self.tm.job.clone() {
            if j.done.load(Ordering::Acquire) {
                self.tm.job = None;
                match j.result.lock().unwrap().take() {
                    // It couldn't read the folder: nothing to show.
                    Some(r) if r.tree.denied => self.tm.failed = true,
                    Some(r) => {
                        self.space.cache.insert(r.root.clone(), r);
                        self.tm.mixes.clear();
                    }
                    None => self.tm.failed = true,
                }
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(150));
            }
        }
        let have = covering(&self.space, &root).is_some();
        if have {
            // Another scan has it: a saved one read late mustn't bring back what's gone since.
            self.tm.loading = None;
        }
        if !have && self.tm.job.is_none() && !self.tm.failed {
            // A saved scan of exactly this folder; else scan it.
            if self.tm.loading.as_ref().is_none_or(|l| l.root != root) {
                self.tm.loading = Some(crate::space::view::Loading::start(root.clone(), ctx));
            }
            match self.tm.loading.as_ref().and_then(|l| l.take()) {
                None => {} // still reading
                Some(Some(r)) if !r.tree.denied => {
                    self.tm.loading = None;
                    self.space.cache.insert(r.root.clone(), Arc::new(r));
                }
                Some(_) => {
                    self.tm.loading = None;
                    self.tm.job = Some(scan::start(root.clone(), None));
                }
            }
        }

        ui.add_space(6.0);
        let mut ev: Option<Ev> = None;
        let title = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| root.display().to_string());
        // Header: the path you're zoomed to (click to go back out), and the
        // controls (on a row of their own in a narrow window).
        let narrow = ui.available_width() < 1100.0;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Tree map").size(19.0).strong().color(th.text));
            ui.add_space(10.0);
            ui.spacing_mut().item_spacing.x = 2.0;
            let mut crumbs = vec![(truncate(&title, 28), Vec::new())];
            for i in 0..self.tm.zoom.len() {
                crumbs.push((truncate(&self.tm.zoom[i], 24), self.tm.zoom[..=i].to_vec()));
            }
            // Long paths: keep the first and the last few.
            let skip = crumbs.len().saturating_sub(5);
            for (i, (label, names)) in crumbs.iter().enumerate() {
                if i > 0 && i <= skip {
                    if i == 1 {
                        ui.label(RichText::new("›  …").color(th.text_faint));
                    }
                    continue;
                }
                if i > 0 {
                    ui.label(RichText::new("›").color(th.text_faint));
                }
                let last = i + 1 == crumbs.len();
                let b = egui::Button::new(RichText::new(label).color(if last { th.text } else { th.text_weak })).frame(false);
                if ui.add(b).clicked() && !last {
                    ev = Some(Ev::Zoom(names.clone()));
                }
            }
            if !narrow {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| self.tree_map_controls(ui));
            }
        });
        if narrow {
            ui.horizontal(|ui| self.tree_map_controls(ui));
        }
        ui.add_space(6.0);

        let Some((r, base)) = covering(&self.space, &root) else {
            // Scanning (or it failed).
            ui.add_space(30.0);
            ui.vertical_centered(|ui| {
                if let Some(j) = &self.tm.job {
                    ui.spinner();
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("Measuring {title}…")).size(16.0).color(th.text));
                    ui.label(RichText::new(format!("{} files, {} so far", folderinfo::group(j.files.load(Ordering::Relaxed)), crate::entries::human_size(j.bytes.load(Ordering::Relaxed)))).color(th.text_weak));
                    ui.add_space(8.0);
                    if ui.button("Stop").clicked() {
                        j.cancel.store(true, Ordering::Relaxed);
                    }
                } else if !self.tm.failed {
                    ui.spinner();
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("Opening {title}…")).size(16.0).color(th.text));
                } else {
                    ui.label(RichText::new("Couldn't measure this folder.").size(16.0).color(th.text));
                    if ui.button("Try again").clicked() {
                        self.tm.failed = false;
                    }
                }
            });
            return;
        };
        let scan_root = r.root.clone();
        // Reclaim spots from the scan's analysis: build junk, caches, duplicates.
        let root_node = r.tree.at(&base).expect("covering checked it");
        let mut zoom_names = base.clone();
        zoom_names.extend(self.tm.zoom.iter().cloned());
        let (zoom_node, zoom) = match r.tree.at(&zoom_names) {
            Some(n) if n.is_dir => (n, self.tm.zoom.clone()),
            _ => (root_node, Vec::new()),
        };
        let zoom_path = self.tm.zoom.iter().fold(root.clone(), |p, n| p.join(n));
        let junk: Vec<(&Path, &str)> = r.analysis.junk.iter().filter(|j| j.path.starts_with(&zoom_path)).map(|j| (j.path.as_path(), j.reason.as_ref())).collect();
        let dupes: std::collections::HashSet<&Path> = r.analysis.dupes.iter().flat_map(|d| d.paths.iter()).filter(|p| p.starts_with(&zoom_path)).map(PathBuf::as_path).collect();

        // Map on the left, details on the right.
        let avail = ui.available_size();
        let side_w = (avail.x * 0.32).clamp(240.0, 320.0);
        let map_w = (avail.x - side_w - 28.0).max(200.0);
        let legend_h = 26.0;
        let map_h = (avail.y - legend_h - 8.0).max(120.0);
        let by_count = self.tm.by_count;
        let mut side_rect: Option<Rect> = None;
        let mut info: Option<SelInfo> = None;
        // The room the window gives, once a resize has settled (dragging the
        // window edge doesn't re-lay out every frame).
        let view = vec2(map_w - 8.0, map_h - 8.0);
        let now = ctx.input(|i| i.time);
        match (self.tm.settled, self.tm.pending) {
            (None, _) => self.tm.settled = Some(view),
            (Some(s), _) if (s - view).length() < 1.0 => self.tm.pending = None,
            (Some(_), Some((pv, t))) if (pv - view).length() < 1.0 => {
                if now - t > 0.25 {
                    self.tm.settled = Some(view);
                    self.tm.pending = None;
                    self.tm.need_fit |= !self.tm.moved;
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_millis(120));
                }
            }
            _ => {
                self.tm.pending = Some((view, now));
                ctx.request_repaint_after(std::time::Duration::from_millis(300));
            }
        }
        let settled = self.tm.settled.unwrap_or(view);
        let room = tmap::room(settled);
        // What's open, listed or promoted (by hand, else the defaults for
        // this much room); keyed by names below the map's root.
        let open_map = &self.tm.open;
        let promoted = &self.tm.promoted;
        let listed = &self.tm.listed;
        let full_of = |n: &[String]| -> Vec<String> {
            let mut v = zoom.clone();
            v.extend_from_slice(n);
            v
        };
        let open_h = |n: &[String], d: usize, spine: bool| open_map.get(&full_of(n)).copied().unwrap_or_else(|| tmap::open_by_default(&room, false, d, spine));
        let open_v = |n: &[String], d: usize, spine: bool| open_map.get(&full_of(n)).copied().unwrap_or_else(|| tmap::open_by_default(&room, true, d, spine));
        let is_promoted = |n: &[String]| !promoted.is_empty() && promoted.contains(&full_of(n));
        let is_listed = |n: &[String]| !listed.is_empty() && listed.contains(&full_of(n));
        let ch_h = tmap::Choices { open: &open_h, promoted: &is_promoted, listed: &is_listed };
        let ch_v = tmap::Choices { open: &open_v, promoted: &is_promoted, listed: &is_listed };
        let mk = |vertical: bool| {
            let o = tmap::FlowOpts { by_count, vertical, show: room.show, cap: MAX_CARDS, width: settled.x - 32.0, card_w: room.card_w, card_h: room.card_h };
            tmap::flow(zoom_node, if vertical { &ch_v } else { &ch_h }, &o)
        };
        let vertical = match self.settings.treemap_orient {
            Orient::Horizontal => false,
            Orient::Vertical => true,
            Orient::Auto => {
                // Looked at again when the window or the root changes, never
                // in the middle of panning or zooming.
                let key = (zoom.clone(), settled.x.round() as i32, settled.y.round() as i32);
                if self.tm.auto_key.as_ref() != Some(&key) && !self.tm.panning {
                    let pick = tmap::pick_vertical(&mk(false), &mk(true), settled, MIN_FIT, self.tm.auto_vertical);
                    self.tm.auto_vertical = Some(pick);
                    self.tm.auto_key = Some(key);
                }
                self.tm.auto_vertical.unwrap_or(false)
            }
        };
        let flow = mk(vertical);
        if self.tm.last_vertical != Some(vertical) {
            self.tm.last_vertical = Some(vertical);
            self.tm.need_fit = true;
        }
        if self.tm.need_fit && !flow.cards.is_empty() {
            self.tm.need_fit = false;
            (self.tm.pan, self.tm.scale) = tmap::start_view(&flow, view, MIN_FIT);
            self.tm.moved = false;
        }
        let root_v = tmap::value(zoom_node, by_count);
        let lines = self.settings.treemap_lines;
        let radius = if lines == Lines::Rounded { 9.0 } else { 0.0 };
        let wires = if lines == Lines::Curved { Vec::new() } else { tmap::wires(&flow, root_v, radius) };
        let mut hovered: Option<usize> = None;
        let fill_t: f32 = if th.dark { 0.7 } else { 0.62 };
        let (pad, line2) = if room.compact { (vec2(11.0, 5.0), 19.0) } else { (vec2(14.0, 9.0), 20.0) };
        let chars = ((room.card_w - pad.x - 20.0) / 7.6) as usize;
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                let (mr, resp) = ui.allocate_exact_size(vec2(map_w, map_h), Sense::click_and_drag());
                let p = ui.painter_at(mr);
                p.rect_filled(mr, CornerRadius::same(10), blend(th.bg, th.card, 0.45));
                // Pan by dragging; Ctrl+wheel zooms at the pointer; the wheel
                // scrolls a list card under the pointer, else pans (below).
                self.tm.panning = resp.dragged();
                if resp.dragged() {
                    self.tm.pan += resp.drag_delta();
                    self.tm.moved = true;
                }
                let (zoom_d, wheel) = if resp.hovered() { ctx.input(|i| (i.zoom_delta(), i.smooth_scroll_delta)) } else { (1.0, egui::Vec2::ZERO) };
                if zoom_d != 1.0 {
                    if let Some(at) = resp.hover_pos() {
                        let old = self.tm.scale;
                        let new = (old * zoom_d).clamp(0.2, 2.5);
                        let local = at - mr.min - vec2(4.0, 4.0);
                        self.tm.pan = local - (local - self.tm.pan) * (new / old);
                        self.tm.scale = new;
                        self.tm.moved = true;
                    }
                }
                let scale = self.tm.scale.max(0.05);
                let origin = mr.min + vec2(4.0, 4.0) + self.tm.pan;
                let to_pt = |q: Pos2| origin + q.to_vec2() * scale;
                let to_screen = |r: Rect| Rect::from_min_max(to_pt(r.min), to_pt(r.max));
                let pointer = resp.hover_pos();
                let sel = self.tm.sel.clone();
                let node_kind = |mixes: &mut MixCache, n: &crate::space::scan::Node| -> Option<crate::entries::Kind> { tmap::file_kind(n).or_else(|| if n.is_dir && !n.aggregate { tmap::dominant(&mixes.get(n), by_count) } else { None }) };
                let kind_of_card = |mixes: &mut MixCache, c: &tmap::Card| -> Option<crate::entries::Kind> { node_kind(mixes, c.node?) };
                let line_col = |mixes: &mut MixCache, c: &tmap::Card| match kind_of_card(mixes, c) {
                    Some(k) => blend(th.card, icons::kind_color(k), 0.75),
                    None => blend(th.card, th.text_faint, 0.5),
                };
                // A listed card's row under the pointer: (row, on its + button).
                let list_scroll = &self.tm.list_scroll;
                let list_hit = |c: &tmap::Card, q: Pos2| -> Option<(usize, bool)> {
                    let m = c.more.as_ref().filter(|m| m.listed)?;
                    let r = to_screen(c.rect);
                    let top = r.top() + tmap::LIST_HEAD * scale;
                    if !r.contains(q) || q.y < top || q.y > r.bottom() - 4.0 * scale {
                        return None;
                    }
                    let off = list_scroll.get(&full_of(&c.names)).copied().unwrap_or(0.0);
                    let k = (((q.y - top) / scale + off) / tmap::ROW_H) as usize;
                    (k < m.rows.len()).then_some((k, q.x < r.left() + 30.0 * scale))
                };
                // Lines first, under the cards.
                if lines == Lines::Curved {
                    let max = if vertical { tmap::PIPE_MAX_V } else { tmap::PIPE_MAX };
                    for c in &flow.cards {
                        let Some(pi) = c.parent else { continue };
                        let (a, b) = (flow.cards[pi].rect, c.rect);
                        if !to_screen(a.union(b)).intersects(mr) {
                            continue;
                        }
                        let col = line_col(&mut self.tm.mixes, c);
                        let w = tmap::pipe_width(c.value, root_v, max) * scale;
                        if vertical {
                            // Down: keep to the rails so no line cuts across a card.
                            let pts: Vec<Pos2> = tmap::curve_down(a, b).into_iter().map(to_pt).collect();
                            p.add(egui::Shape::line(pts, Stroke::new(w, col)));
                        } else {
                            let pts = tmap::curve(a, b, vertical).map(to_pt);
                            p.add(egui::epaint::CubicBezierShape::from_points_stroke(pts, false, Color32::TRANSPARENT, Stroke::new(w, col)));
                        }
                    }
                } else {
                    for w in &wires {
                        let bb = w.pts.iter().fold(Rect::NOTHING, |b, q| b.union(Rect::from_min_max(*q, *q))).expand(w.width);
                        if !to_screen(bb).intersects(mr) {
                            continue;
                        }
                        let col = line_col(&mut self.tm.mixes, &flow.cards[w.card]);
                        let pts: Vec<Pos2> = tmap::rounded(&w.pts, radius).into_iter().map(to_pt).collect();
                        p.add(egui::Shape::line(pts, Stroke::new(w.width * scale, col)));
                    }
                }
                let readable = 13.0 * scale >= 11.0;
                let f = |x: f32| FontId::proportional(x * scale);
                for (i, c) in flow.cards.iter().enumerate() {
                    let r = to_screen(c.rect);
                    if !r.intersects(mr) {
                        continue;
                    }
                    let is_hover = pointer.is_some_and(|q| r.contains(q));
                    if is_hover {
                        hovered = Some(i);
                    }
                    let listed_card = c.more.as_ref().is_some_and(|m| m.listed);
                    let round = CornerRadius::same((10.0 * scale).clamp(2.0, 12.0) as u8);
                    let kind = kind_of_card(&mut self.tm.mixes, c);
                    let accent = match (c.node, kind) {
                        (Some(n), _) if n.unseen => th.line,
                        (_, Some(k)) => icons::kind_color(k),
                        (Some(n), None) if n.is_dir => th.folder,
                        _ => th.text_faint,
                    };
                    let fill = if is_hover && !listed_card { th.hover } else { th.card };
                    p.rect_filled(r, round, fill);
                    p.rect_stroke(r, round, Stroke::new(1.0_f32, th.line), egui::StrokeKind::Inside);
                    // The type color as a bar on the left, where the line comes in.
                    let bar = Rect::from_min_size(r.min, vec2(4.0 * scale, r.height().min(c.rect.height().min(tmap::CARD_H) * scale)));
                    p.rect_filled(bar.shrink2(vec2(0.0, 8.0 * scale)), CornerRadius::same(2), blend(th.card, accent, fill_t + 0.2));
                    let full = full_of(&c.names);
                    let path = full.iter().fold(root.clone(), |p, x| p.join(x));
                    if c.more.is_none() {
                        let reclaim = junk.iter().any(|(j, _)| *j == path.as_path()) || dupes.contains(path.as_path());
                        if reclaim {
                            p.rect_stroke(r, round, Stroke::new(2.0_f32, th.warn), egui::StrokeKind::Inside);
                        }
                        if sel.as_ref() == Some(&full) || (sel.is_none() && c.parent.is_none()) {
                            p.rect_stroke(r, round, Stroke::new(2.0_f32, th.accent), egui::StrokeKind::Inside);
                        }
                    }
                    let tl = r.min + pad * scale;
                    if let Some(m) = &c.more {
                        let v = if by_count { format!("{} files", folderinfo::group(m.files)) } else { crate::entries::human_size(m.bytes) };
                        if m.listed {
                            if readable {
                                p.text(tl, Align2::LEFT_TOP, format!("{} more · {v}", folderinfo::group(m.count as u64)), f(13.5), th.text);
                                p.text(pos2(r.right(), r.top()) + vec2(-12.0, pad.y) * scale, Align2::RIGHT_TOP, "fold", f(12.5), th.text_faint);
                            }
                            let off = self.tm.list_scroll.get(&full).copied().unwrap_or(0.0);
                            let body = Rect::from_min_max(pos2(r.left(), r.top() + tmap::LIST_HEAD * scale), pos2(r.right(), r.bottom() - 4.0 * scale));
                            let lp = p.with_clip_rect(body.intersect(mr));
                            let maxv = m.rows.iter().map(|n| tmap::value(n, by_count)).max().unwrap_or(1).max(1);
                            let first = (off / tmap::ROW_H) as usize;
                            let hit = pointer.and_then(|q| list_hit(c, q));
                            for (k, n) in m.rows.iter().enumerate().skip(first).take(tmap::LIST_ROWS + 1) {
                                let top = body.top() + (k as f32 * tmap::ROW_H - off) * scale;
                                let row = Rect::from_min_size(pos2(r.left(), top), vec2(r.width(), tmap::ROW_H * scale));
                                let hot = hit.is_some_and(|(hk, _)| hk == k);
                                if hot {
                                    lp.rect_filled(row.shrink2(vec2(4.0, 1.0) * scale), CornerRadius::same(4), th.hover);
                                }
                                let mid = row.center().y - 2.0 * scale;
                                // + makes the row a card of its own.
                                let at = pos2(row.left() + 16.0 * scale, mid);
                                let on_plus = hit.is_some_and(|(hk, a)| hk == k && a);
                                let rad = 6.5 * scale;
                                lp.circle_stroke(at, rad, Stroke::new(1.0_f32, if on_plus { th.accent } else { th.text_faint }));
                                let h = rad * 0.5;
                                lp.line_segment([at - vec2(h, 0.0), at + vec2(h, 0.0)], Stroke::new(1.5_f32, th.text_weak));
                                lp.line_segment([at - vec2(0.0, h), at + vec2(0.0, h)], Stroke::new(1.5_f32, th.text_weak));
                                let rv = tmap::value(n, by_count);
                                if readable {
                                    let name = if n.unseen { "Not readable".to_string() } else { n.name.clone() };
                                    lp.text(pos2(row.left() + 30.0 * scale, mid), Align2::LEFT_CENTER, truncate(&name, chars.saturating_sub(9).max(8)), f(13.0), th.text);
                                    let sz = if by_count { folderinfo::group(n.files) } else { crate::entries::human_size(n.size) };
                                    lp.text(pos2(row.right() - 10.0 * scale, mid), Align2::RIGHT_CENTER, sz, f(12.0), th.text_weak);
                                }
                                let bw = ((r.width() - 40.0 * scale) * rv as f32 / maxv as f32).max(1.0);
                                let bc = node_kind(&mut self.tm.mixes, n).map(icons::kind_color).unwrap_or(th.text_faint);
                                lp.rect_filled(Rect::from_min_size(pos2(row.left() + 30.0 * scale, row.bottom() - 5.0 * scale), vec2(bw, 2.5 * scale)), CornerRadius::ZERO, blend(th.card, bc, fill_t + 0.2));
                            }
                            // Where the list is scrolled to.
                            if m.rows.len() > tmap::LIST_ROWS {
                                let track = Rect::from_min_max(pos2(body.right() - 5.0 * scale, body.top() + 2.0), pos2(body.right() - 2.0 * scale, body.bottom() - 2.0));
                                let total = m.rows.len() as f32 * tmap::ROW_H;
                                let vis = tmap::LIST_ROWS as f32 * tmap::ROW_H;
                                let t0 = track.top() + track.height() * off / total;
                                let t1 = (t0 + track.height() * vis / total).min(track.bottom());
                                p.rect_filled(Rect::from_x_y_ranges(track.x_range(), t0..=t1), CornerRadius::same(2), th.text_faint);
                            }
                        } else if readable {
                            p.text(tl, Align2::LEFT_TOP, format!("+{} more", folderinfo::group(m.count as u64)), f(14.0), th.text);
                            p.text(tl + vec2(0.0, line2) * scale, Align2::LEFT_TOP, format!("{v} · click to list"), f(12.5), th.text_weak);
                        }
                    } else if let (Some(n), true) = (c.node, readable) {
                        let name = if c.parent.is_none() { title.clone() } else if n.unseen { "Not readable".into() } else { n.name.clone() };
                        p.text(tl, Align2::LEFT_TOP, truncate(&name, chars), f(14.0), th.text);
                        let mut line = if by_count { format!("{} files", folderinfo::group(n.files)) } else { crate::entries::human_size(n.size) };
                        if n.is_dir && !n.aggregate {
                            line = if by_count { format!("{line} · {}", crate::entries::human_size(n.size)) } else { format!("{line} · {} files", folderinfo::group(n.files)) };
                        }
                        p.text(tl + vec2(0.0, line2) * scale, Align2::LEFT_TOP, line, f(12.5), th.text_weak);
                        // A folder's type mix as a thin strip along the bottom.
                        if n.is_dir && !n.aggregate {
                            let m = self.tm.mixes.get(n);
                            let tot: u64 = m.iter().map(|(b, fl)| if by_count { *fl } else { *b }).sum();
                            if tot > 0 {
                                let sr = Rect::from_min_size(r.left_bottom() + vec2(pad.x, -9.0) * scale, vec2(r.width() - (pad.x + 30.0) * scale, 4.0 * scale));
                                let mut x = sr.left();
                                for (ki, (b, fl)) in m.iter().enumerate() {
                                    let v = if by_count { *fl } else { *b };
                                    let w = sr.width() * v as f32 / tot as f32;
                                    if w > 0.5 {
                                        p.rect_filled(Rect::from_min_size(pos2(x, sr.top()), vec2(w, sr.height())), CornerRadius::ZERO, icons::kind_color(KINDS[ki]));
                                    }
                                    x += w;
                                }
                            }
                        }
                    }
                    // Open or closed: a small knob where the lines leave.
                    if c.has_kids {
                        let at = if vertical { pos2(r.left() + tmap::TRUNK_IN * scale, r.bottom()) } else { r.right_center() };
                        let rad = 8.0 * scale;
                        p.circle_filled(at, rad, th.card);
                        p.circle_stroke(at, rad, Stroke::new(1.0_f32, th.text_faint));
                        let h = rad * 0.5;
                        p.line_segment([at - vec2(h, 0.0), at + vec2(h, 0.0)], Stroke::new(1.5_f32, th.text_weak));
                        if !c.open {
                            p.line_segment([at - vec2(0.0, h), at + vec2(0.0, h)], Stroke::new(1.5_f32, th.text_weak));
                        }
                    }
                }
                // Clicks: open or close a folder (and select it), "+K more"
                // opens its list, + on a row makes it a card; double-click
                // goes into a folder.
                if let Some(i) = hovered {
                    let c = &flow.cards[i];
                    let full = full_of(&c.names);
                    // A row of a list card stands in for its own node.
                    let row = pointer.and_then(|q| list_hit(c, q)).map(|(k, plus)| {
                        let n = c.more.as_ref().unwrap().rows[k];
                        let mut nm = full.clone();
                        nm.push(n.name.clone());
                        (n, nm, plus)
                    });
                    let target: Option<(&crate::space::scan::Node, Vec<String>)> = match (&row, c.node) {
                        (Some((n, nm, _)), _) => Some((*n, nm.clone())),
                        (None, Some(n)) => Some((n, full.clone())),
                        _ => None,
                    };
                    let tpath = target.as_ref().map(|(_, nm)| nm.iter().fold(root.clone(), |p, x| p.join(x)));
                    // Both clicks must hit the same card or row: one canvas
                    // response covers them all, and egui only checks the time.
                    if crate::clickguard::double_clicked(&resp, ("treemap", &tpath)) {
                        if let (Some((n, nm)), Some(tp)) = (&target, &tpath) {
                            let is_root = row.is_none() && c.parent.is_none();
                            if n.is_dir && !n.aggregate && !n.unseen && !is_root {
                                ev = Some(Ev::Zoom(nm.clone()));
                            } else if !n.is_dir && !n.aggregate && !n.unseen {
                                ev = Some(Ev::Open(tp.clone()));
                            }
                        }
                    } else if resp.clicked() {
                        ev = Some(match (&row, &c.more) {
                            (Some((_, nm, true)), _) => Ev::Promote(nm.clone()),
                            (Some((_, nm, false)), _) => Ev::Select(nm.clone()),
                            (None, Some(m)) => Ev::List(full.clone(), !m.listed),
                            _ if c.has_kids => Ev::Toggle(full.clone(), c.open),
                            _ => Ev::Select(full.clone()),
                        });
                    }
                    if resp.secondary_clicked() {
                        if let Some((_, nm)) = &target {
                            self.tm.menu = Some(nm.clone());
                            self.tm.sel = Some(nm.clone());
                        }
                    }
                    // Hover details.
                    if !resp.dragged() {
                        let is_row = row.is_some();
                        let is_root = !is_row && c.parent.is_none();
                        // The folder it's a share of.
                        let parent_v = c.parent.map(|pi| flow.cards[pi].value);
                        let tinfo = target.as_ref().map(|(n, _)| (*n, tmap::value(n, by_count), kind_of_card(&mut self.tm.mixes, c).filter(|_| !is_row).or_else(|| node_kind(&mut self.tm.mixes, n))));
                        let est = tpath.as_ref().and_then(|tp| self.estimates.get(&vec![tp.clone()]).and_then(|j| j.result()));
                        let junk_reason = tpath.as_ref().and_then(|tp| junk.iter().find(|(j, _)| *j == tp.as_path()).map(|(_, r)| r.to_string()));
                        let is_dupe = tpath.as_ref().is_some_and(|tp| dupes.contains(tp.as_path()));
                        let more = c.more.as_ref().map(|m| (m.count, m.bytes, m.files, m.listed));
                        resp.clone().on_hover_ui_at_pointer(|ui| {
                            ui.set_max_width(320.0);
                            let Some((node, value, kind)) = tinfo else {
                                if let Some((k, bytes, files, listed)) = more {
                                    ui.label(RichText::new(format!("{} more items", folderinfo::group(k as u64))).strong());
                                    ui.label(format!("{}  ·  {} files", crate::entries::human_size(bytes), folderinfo::group(files)));
                                    ui.label(RichText::new(if listed { "Wheel to scroll, + on a row makes it a card, click the top to fold" } else { "Click to list them all" }).color(th.text_faint).small());
                                }
                                return;
                            };
                            let name = if node.unseen { "Not readable (system files, no access)".to_string() } else if is_root { title.clone() } else { node.name.clone() };
                            ui.label(RichText::new(truncate(&name, 48)).strong());
                            ui.label(format!("{}  ·  {} file{}", crate::entries::human_size(node.size), folderinfo::group(node.files), if node.files == 1 { "" } else { "s" }));
                            if let Some(pv) = parent_v {
                                ui.label(RichText::new(format!("{:.1}% of its folder", value as f64 * 100.0 / pv.max(1) as f64)).color(th.text_weak));
                            }
                            if let Some(k) = kind {
                                ui.label(RichText::new(format!("Mostly {}", kind_name(k).to_lowercase())).color(th.text_weak));
                            }
                            if node.newest > 0 {
                                ui.label(RichText::new(format!("Last change {}", folderinfo::ago(node.newest, folderinfo::now_secs()))).color(th.text_weak));
                            }
                            if let Some(r) = junk_reason {
                                ui.label(RichText::new(format!("Reclaimable: {r}")).color(th.warn));
                            }
                            if is_dupe {
                                ui.label(RichText::new("Likely a duplicate").color(th.warn));
                            }
                            if let Some(e) = est {
                                ui.label(RichText::new(format!("Compressed: {}", e.headline())).color(th.text_weak));
                            }
                            if is_row {
                                ui.label(RichText::new("Click + to make it a card").color(th.text_faint).small());
                            } else if node.is_dir && !node.aggregate && !is_root {
                                ui.label(RichText::new("Click to open or close, double-click to go in").color(th.text_faint).small());
                            }
                        });
                    }
                }
                // The wheel: scrolls a list card under the pointer, else pans.
                if zoom_d == 1.0 && wheel != egui::Vec2::ZERO {
                    let list = hovered.map(|i| &flow.cards[i]).and_then(|c| c.more.as_ref().filter(|m| m.listed && m.rows.len() > tmap::LIST_ROWS).map(|m| (full_of(&c.names), m.rows.len())));
                    match list {
                        Some((key, n)) => {
                            let max = (n - tmap::LIST_ROWS) as f32 * tmap::ROW_H;
                            let e = self.tm.list_scroll.entry(key).or_insert(0.0);
                            *e = (*e - wheel.y / scale).clamp(0.0, max);
                        }
                        None => {
                            self.tm.pan += wheel;
                            self.tm.moved = true;
                        }
                    }
                    ctx.request_repaint();
                }
                if resp.dragged() {
                    ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                }
                if flow.capped {
                    p.text(mr.right_bottom() - vec2(10.0, 8.0), Align2::RIGHT_BOTTOM, "Showing the biggest parts", FontId::proportional(13.0), th.text_faint);
                }
                if zoom_node.children.is_empty() {
                    p.text(mr.center(), Align2::CENTER_CENTER, "Empty folder", FontId::proportional(15.0), th.text_faint);
                }
                // Right-click menu for the card.
                let menu_names = self.tm.menu.clone();
                resp.context_menu(|ui| {
                    let Some(names) = &menu_names else { return };
                    let full = names.iter().fold(root.clone(), |p, x| p.join(x));
                    let mut scan_names = base.clone();
                    scan_names.extend(names.iter().cloned());
                    let node = r.tree.at(&scan_names);
                    let real = node.is_some_and(|n| !n.aggregate && !n.unseen);
                    let is_dir = node.is_some_and(|n| n.is_dir);
                    if ui.add_enabled(real, egui::Button::new("Open")).clicked() {
                        ev = Some(Ev::Open(full.clone()));
                        ui.close_menu();
                    }
                    if ui.add_enabled(real, egui::Button::new("Show in folder")).clicked() {
                        ev = Some(Ev::Reveal(full.clone()));
                        ui.close_menu();
                    }
                    if is_dir && real && *names != zoom && ui.button("Go into it").clicked() {
                        ev = Some(Ev::Zoom(names.clone()));
                        ui.close_menu();
                    }
                    if is_dir && real && ui.button("Open whole subtree").clicked() {
                        ev = Some(Ev::Subtree(full.clone()));
                        ui.close_menu();
                    }
                    if ui.add_enabled(real, egui::Button::new("Compression estimate")).clicked() {
                        ev = Some(Ev::Estimate(full.clone()));
                        ui.close_menu();
                    }
                    if ui.add_enabled(real, egui::Button::new("Ask Claude about this")).clicked() {
                        ev = Some(Ev::Ask(full.clone()));
                        ui.close_menu();
                    }
                    ui.separator();
                    let can_recycle = real && !names.is_empty();
                    if ui.add_enabled(can_recycle, egui::Button::new("Move to Recycle Bin…")).clicked() {
                        ev = Some(Ev::Recycle(full.clone(), node.map(|n| n.size).unwrap_or(0)));
                        ui.close_menu();
                    }
                });
                // Legend.
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    for k in KINDS.iter().skip(1) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let (dr, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                            ui.painter().circle_filled(dr.center(), 4.5, icons::kind_color(*k));
                            ui.label(RichText::new(kind_name(*k)).color(th.text_weak).small());
                        });
                    }
                    let (dr, _) = ui.allocate_exact_size(vec2(12.0, 10.0), Sense::hover());
                    ui.painter().rect_stroke(dr, CornerRadius::same(2), Stroke::new(2.0_f32, th.warn), egui::StrokeKind::Inside);
                    ui.label(RichText::new("Could go").color(th.text_weak).small());
                    ui.label(RichText::new("·  drag to move, Ctrl+wheel to zoom").color(th.text_faint).small());
                });
            });
            ui.add_space(8.0);
            // Room for the details of the selected block (or the folder
            // zoomed to), drawn below once the scan isn't borrowed.
            let (sr, _) = ui.allocate_exact_size(vec2(side_w, map_h + legend_h), Sense::hover());
            side_rect = Some(sr);
            let sel_names = self.tm.sel.clone().filter(|s| s.starts_with(&zoom)).unwrap_or_else(|| zoom.clone());
            let mut scan_names = base.clone();
            scan_names.extend(sel_names.iter().cloned());
            if let Some(node) = r.tree.at(&scan_names) {
                let full = sel_names.iter().fold(root.clone(), |p, x| p.join(x));
                let parent = scan_names.split_last().and_then(|(_, rest)| r.tree.at(rest)).filter(|_| !sel_names.is_empty());
                let name = if sel_names.is_empty() {
                    title.clone()
                } else if node.unseen {
                    "Not readable".to_string()
                } else {
                    node.name.clone()
                };
                info = Some(SelInfo {
                    name,
                    size: node.size,
                    files: node.files,
                    newest: node.newest,
                    is_dir: node.is_dir,
                    real: !node.aggregate && !node.unseen,
                    share: parent.map(|p| tmap::value(node, by_count) as f64 * 100.0 / tmap::value(p, by_count).max(1) as f64),
                    mix: self.tm.mixes.get(node),
                    kids: node.children.iter().take(20).map(|k| (k.name.clone(), k.size, k.files, k.is_dir, k.aggregate)).collect(),
                    junk_reason: junk.iter().find(|(j, _)| *j == full.as_path()).map(|(_, r)| r.to_string()),
                    junk_inside: junk.iter().filter(|(j, _)| j.starts_with(&full) && *j != full.as_path()).count(),
                    dupe: dupes.contains(full.as_path()),
                    top: sel_names.is_empty(),
                    full,
                });
            }
        });
        let _ = scan_root;
        if let (Some(sr), Some(info)) = (side_rect, info) {
            ui.allocate_new_ui(egui::UiBuilder::new().max_rect(sr), |ui| {
                egui::ScrollArea::vertical().id_salt("tm-side").auto_shrink([false, false]).show(ui, |ui| {
                    if let Some(e) = self.tree_map_details(ui, &info, by_count) {
                        ev = Some(e);
                    }
                });
            });
        }

        match ev {
            Some(Ev::Zoom(names)) => {
                self.tm.sel = Some(names.clone());
                self.tm.zoom = names;
                self.tm.need_fit = true;
            }
            Some(Ev::Select(names)) => self.tm.sel = Some(names),
            Some(Ev::Toggle(names, open)) => {
                self.tm.open.insert(names.clone(), !open);
                self.tm.sel = Some(names);
            }
            Some(Ev::List(names, on)) => {
                if on {
                    self.tm.listed.insert(names);
                } else {
                    self.tm.listed.remove(&names);
                }
            }
            Some(Ev::Promote(names)) => {
                self.tm.promoted.insert(names.clone());
                self.tm.sel = Some(names);
            }
            Some(Ev::Open(p)) => self.actions.push(Action::Open(p)),
            Some(Ev::Reveal(p)) => self.actions.push(Action::Reveal(p)),
            Some(Ev::Subtree(p)) => self.actions.push(Action::Subtree(p)),
            Some(Ev::Ask(p)) => self.actions.push(Action::AskClaude(vec![p])),
            Some(Ev::Estimate(p)) => {
                self.estimate(std::slice::from_ref(&p));
            }
            Some(Ev::Recycle(p, bytes)) => self.confirm = Some(Confirm::Recycle(vec![p], bytes)),
            None => {}
        }
    }

    /// The toolbar: back, size or count, fit, direction, line style.
    fn tree_map_controls(&mut self, ui: &mut egui::Ui) {
        ui.spacing_mut().item_spacing.x = 6.0;
        if ui.button("Back to files").clicked() {
            self.tab().view = TabView::Files;
        }
        let by_count = self.tm.by_count;
        if ui.selectable_label(by_count, "By count").on_hover_text("Lines sized and colored by how many files").clicked() && !by_count {
            self.tm.by_count = true;
        }
        if ui.selectable_label(!by_count, "By size").on_hover_text("Lines sized and colored by how much space").clicked() && by_count {
            self.tm.by_count = false;
        }
        ui.separator();
        if ui.button("Fit").on_hover_text("Back to the start view").clicked() {
            self.tm.need_fit = true;
        }
        let o = self.settings.treemap_orient;
        for (v, label, tip) in [(Orient::Vertical, "Down", "A hanging tree, in columns; scrolls down"), (Orient::Horizontal, "Across", "Left to right; scrolls sideways"), (Orient::Auto, "Auto", "Whichever shows more of the tree in this window")] {
            if ui.selectable_label(o == v, label).on_hover_text(tip).clicked() && o != v {
                self.settings.treemap_orient = v;
                self.tm.auto_key = None;
                self.tm.need_fit = true;
                self.save_soon();
            }
        }
        ui.separator();
        let mut lines = self.settings.treemap_lines;
        let name = |l: Lines| match l {
            Lines::Curved => "Curved",
            Lines::Rounded => "Rounded",
            Lines::Straight => "Straight",
        };
        egui::ComboBox::from_id_salt("tm-lines").selected_text(format!("Lines: {}", name(lines))).width(124.0).show_ui(ui, |ui| {
            for l in [Lines::Curved, Lines::Rounded, Lines::Straight] {
                ui.selectable_value(&mut lines, l, name(l));
            }
        });
        if lines != self.settings.treemap_lines {
            self.settings.treemap_lines = lines;
            self.save_soon();
        }
    }

    /// The side panel: one block, its numbers, what could go, and actions.
    fn tree_map_details(&mut self, ui: &mut egui::Ui, i: &SelInfo, by_count: bool) -> Option<Ev> {
        let th = self.theme;
        let mut ev = None;
        let real = i.real;
        let full = i.full.as_path();
        ui.label(RichText::new(truncate(&i.name, 30)).size(16.0).strong().color(th.text));
        // Copy: the block and its biggest children.
        ui.horizontal(|ui| {
            if let Some(w) = agentcopy::buttons(ui, th.text_faint) {
                let c = agentcopy::tree_block(&agentcopy::Block {
                    path: full,
                    size: i.size,
                    files: i.files,
                    is_dir: i.is_dir,
                    newest: i.newest,
                    share: i.share,
                    kids: &i.kids,
                    reclaim: i.junk_reason.as_deref(),
                    dupe: i.dupe,
                });
                let msg = agentcopy::copy(ui.ctx(), &c, w);
                self.toast(msg);
            }
        });
        ui.label(RichText::new(truncate(&full.display().to_string(), 60)).color(th.text_faint).small()).on_hover_text(full.display().to_string());
        ui.add_space(6.0);
        ui.label(RichText::new(crate::entries::human_size(i.size)).size(22.0).color(th.text));
        let mut facts = vec![format!("{} file{}", folderinfo::group(i.files), if i.files == 1 { "" } else { "s" })];
        if let Some(sh) = i.share {
            facts.push(format!("{sh:.1}% of its folder"));
        }
        ui.label(RichText::new(facts.join("  ·  ")).color(th.text_weak).small());
        if i.newest > 0 {
            ui.label(RichText::new(format!("Last change {}", folderinfo::ago(i.newest, folderinfo::now_secs()))).color(th.text_weak).small());
        }
        // Type strip.
        let mix = i.mix;
        let total: u64 = mix.iter().map(|(b, f)| if by_count { *f } else { *b }).sum();
        if total > 0 {
            ui.add_space(6.0);
            let (sr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 8.0), Sense::hover());
            let mut x = sr.left();
            let mut order: Vec<usize> = (0..KINDS.len()).collect();
            order.sort_by_key(|&k| std::cmp::Reverse(if by_count { mix[k].1 } else { mix[k].0 }));
            for &k in &order {
                let v = if by_count { mix[k].1 } else { mix[k].0 };
                let w = sr.width() * v as f32 / total as f32;
                if w > 0.5 {
                    ui.painter().rect_filled(Rect::from_min_size(pos2(x, sr.top()), vec2(w, sr.height())), CornerRadius::same(2), icons::kind_color(KINDS[k]));
                }
                x += w;
            }
            let tops: Vec<String> = order
                .iter()
                .take(3)
                .filter(|&&k| (if by_count { mix[k].1 } else { mix[k].0 }) > 0)
                .map(|&k| {
                    let v = if by_count { mix[k].1 } else { mix[k].0 };
                    format!("{} {:.0}%", kind_name(KINDS[k]), v as f64 * 100.0 / total as f64)
                })
                .collect();
            ui.label(RichText::new(tops.join("  ·  ")).color(th.text_weak).small());
        }
        // What could go.
        if let Some(reason) = &i.junk_reason {
            ui.add_space(6.0);
            ui.label(RichText::new(format!("Reclaimable: {reason}")).color(th.warn));
        } else if i.junk_inside > 0 {
            ui.add_space(6.0);
            ui.label(RichText::new(format!("{} build or cache folder{} inside (outlined)", i.junk_inside, if i.junk_inside == 1 { "" } else { "s" })).color(th.warn).small());
        }
        if i.dupe {
            ui.label(RichText::new("Likely a duplicate: the same name and size elsewhere").color(th.warn).small());
        }

        // Compression estimate.
        if real {
            ui.add_space(8.0);
            egui::Frame::new().fill(th.card).corner_radius(10).inner_margin(10).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("Compression estimate").color(th.text_weak).small().strong());
                self.estimate_body(ui, &[full.to_path_buf()], true);
            });
        }

        // Actions.
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(real, egui::Button::new("Open")).clicked() {
                ev = Some(Ev::Open(full.to_path_buf()));
            }
            if ui.add_enabled(real, egui::Button::new("Show in folder")).clicked() {
                ev = Some(Ev::Reveal(full.to_path_buf()));
            }
            if i.is_dir && real && ui.button("Open whole subtree").clicked() {
                ev = Some(Ev::Subtree(full.to_path_buf()));
            }
            if real && ui.button("Ask Claude").clicked() {
                ev = Some(Ev::Ask(full.to_path_buf()));
            }
        });
        if real && !i.top {
            ui.add_space(4.0);
            let b = egui::Button::new(RichText::new(format!("Move to Recycle Bin…  {}", crate::entries::human_size(i.size))).color(th.danger));
            if ui.add(b).on_hover_text("Asks first. Undo (Ctrl+Z) brings it back.").clicked() {
                ev = Some(Ev::Recycle(full.to_path_buf(), i.size));
            }
        }
        ui.add_space(8.0);
        ui.label(RichText::new("Click a folder to open or close it; double-click to go in; the path at the top goes back out. \"+K more\" opens a list; + on a row makes it a card. Right-click a card for more.").color(th.text_faint).small());
        ev
    }

    // ------------------------------------------------------------ compression estimates

    /// Start estimating `paths` (or keep the one running or done).
    pub fn estimate(&mut self, paths: &[PathBuf]) -> Arc<compress::Job> {
        if let Some(j) = self.estimates.get(paths) {
            return j.clone();
        }
        let c = (*self.repaint).clone();
        let j = compress::start(paths.to_vec(), move || c.request_repaint());
        self.estimates.insert(paths.to_vec(), j.clone());
        j
    }

    /// An estimate's progress or result, with a button to start one.
    pub fn estimate_body(&mut self, ui: &mut egui::Ui, paths: &[PathBuf], copies: bool) {
        let th = self.theme;
        let Some(j) = self.estimates.get(paths).cloned() else {
            ui.label(RichText::new("How much smaller would this be compressed? Samples a few files of each type; reads only, changes nothing.").color(th.text_weak).small());
            if ui.button("Estimate").clicked() {
                self.estimate(paths);
            }
            return;
        };
        if !j.is_done() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new(format!("Looking at {} files…", folderinfo::group(j.files.load(Ordering::Relaxed)))).color(th.text_weak).small());
                if ui.small_button("Cancel").clicked() {
                    j.cancel.store(true, Ordering::Relaxed);
                    self.estimates.remove(paths);
                }
            });
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
            return;
        }
        let Some(e) = j.result() else {
            ui.label(RichText::new("Stopped.").color(th.text_weak).small());
            if ui.small_button("Estimate again").clicked() {
                self.estimates.remove(paths);
                self.estimate(paths);
            }
            return;
        };
        ui.label(RichText::new(e.headline()).color(th.text));
        if e.bytes > 0 {
            let (br, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
            ui.painter().rect_filled(br, CornerRadius::same(3), th.line);
            ui.painter().rect_filled(Rect::from_min_size(br.min, vec2(br.width() * e.share() as f32, br.height())), CornerRadius::same(3), th.good);
        }
        for g in e.top(3) {
            ui.label(RichText::new(format!("{}  saves {} of {}", compress::ext_label(&g.ext), crate::entries::human_size(g.saved()), crate::entries::human_size(g.bytes))).color(th.text_weak).small());
        }
        if e.skipped_bytes > 0 {
            ui.label(RichText::new(format!("{} is already compressed (video, photos, archives) and left as is.", crate::entries::human_size(e.skipped_bytes))).color(th.text_faint).small());
        }
        if e.partial {
            ui.label(RichText::new("Part of it was counted (very many files, or some couldn't be read).").color(th.text_faint).small());
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if copies {
                if let Some(w) = agentcopy::buttons(ui, th.text_faint) {
                    let msg = agentcopy::copy(ui.ctx(), &agentcopy::compression(&e), w);
                    self.toast(msg);
                }
            }
            if ui.add(egui::Button::new(RichText::new("Again").small().color(th.text_faint)).frame(false)).on_hover_text("Estimate again").clicked() {
                self.estimates.remove(paths);
                self.estimate(paths);
            }
        });
    }

    /// The small window for right-click → Compression estimate.
    pub fn estimate_window(&mut self, ctx: &egui::Context) {
        let Some(paths) = self.est_window.clone() else { return };
        let th = self.theme;
        let mut open = true;
        let screen = ctx.screen_rect();
        let title = if paths.len() == 1 { paths[0].file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| paths[0].display().to_string()) } else { format!("{} items", paths.len()) };
        egui::Window::new("Compression estimate")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(360.0_f32.min(screen.width() - 40.0))
            .max_width(screen.width() - 40.0)
            .max_height(screen.height() - 80.0)
            .show(ctx, |ui| {
                ui.label(RichText::new(truncate(&title, 44)).strong().color(th.text));
                ui.add_space(4.0);
                self.estimate_body(ui, &paths, true);
                ui.add_space(4.0);
                ui.label(RichText::new("Estimated with a fast compressor; Windows' built-in compression usually saves somewhat less.").color(th.text_faint).small());
            });
        if !open {
            // Closing stops a running estimate.
            if let Some(j) = self.estimates.get(&paths) {
                if !j.is_done() {
                    j.cancel.store(true, Ordering::Relaxed);
                    self.estimates.remove(&paths);
                }
            }
            self.est_window = None;
        }
    }
}
