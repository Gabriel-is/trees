//! "What's using space": the scan screen, the sunburst map, categories,
//! space over time, cleanup ideas and the largest files.

use std::collections::{HashMap, HashSet};
use std::f32::consts::{PI, TAU};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;

use eframe::egui::{self, pos2, vec2, Align2, Color32, CornerRadius, FontId, Mesh, Pos2, Rect, RichText, Sense, Stroke};

use super::categories::CATEGORIES;
use super::history::{self, DriveSample, Snapshot};
use super::scan::{self, Node, ScanJob, ScanResult};
use super::tips::{self, Tip};
use crate::agentcopy;
use crate::app::{truncate, Action, App, Confirm};
use crate::entries::{self, human_size};
use crate::icons;
use crate::theme::{category_color, Theme};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SpaceTab {
    #[default]
    Map,
    Using,
    Time,
    Clean,
    Largest,
}

#[derive(Default)]
pub struct SpaceState {
    pub target: Option<PathBuf>,
    pub job: Option<Arc<ScanJob>>,
    pub result: Option<Arc<ScanResult>>,
    /// The saved scan being read.
    pub loading: Option<Loading>,
    pub tab: SpaceTab,
    /// Where the map is drilled to, as names below the root.
    pub path: Vec<String>,
    /// Files changed since the scan.
    pub stale: bool,
    pub recycle: Option<(u64, usize)>,
    /// Every drive has its own bin, so counting can mean waking them all.
    pub recycle_rx: Option<Receiver<Option<(u64, usize)>>>,
    /// What the "Over time" page shows, read on a thread (the files only grow).
    pub past_rx: Option<Receiver<(Vec<Snapshot>, Vec<DriveSample>)>>,
    /// The Recycle Bin being emptied.
    pub emptying: Option<Receiver<Result<(), String>>>,
    /// A folder's smaller files being listed: (title, files).
    pub small: Option<Receiver<(String, Vec<entries::Entry>)>>,
    pub snapshots: Vec<Snapshot>,
    pub samples: Vec<DriveSample>,
    pub tips: Vec<Tip>,
    pub open_tip: Option<&'static str>,
    /// Recycled or deleted since the scan, and really gone.
    pub gone: HashSet<PathBuf>,
    /// On their way to the Recycle Bin.
    pub moving: HashSet<PathBuf>,
    /// Caches that could only go in part: how much went.
    pub partly: std::collections::HashMap<PathBuf, u64>,
    /// In the Recycle Bin since the scan: still taking space.
    pub binned: u64,
    /// Space that's really back since the scan.
    pub freed: u64,
    pub note: Option<String>,
    /// Scans of other folders this session, so switching back is instant.
    pub cache: std::collections::HashMap<PathBuf, Arc<ScanResult>>,
}

/// A saved scan being read on a thread (a whole drive's can be 250 MB).
pub struct Loading {
    pub root: PathBuf,
    rx: Receiver<Option<ScanResult>>,
}

impl Loading {
    pub fn start(root: PathBuf, ctx: &egui::Context) -> Loading {
        let (tx, rx) = channel();
        let (r, c) = (root.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(load_scan(&r));
            c.request_repaint();
        });
        Loading { root, rx }
    }

    /// None while it's still being read; Some(None) when there is none.
    pub fn take(&self) -> Option<Option<ScanResult>> {
        match self.rx.try_recv() {
            Ok(r) => Some(r),
            Err(TryRecvError::Disconnected) => Some(None),
            Err(TryRecvError::Empty) => None,
        }
    }
}

/// The files the map lumps together as "N smaller files": those in `dir` that
/// aren't shown by name. Biggest first. Online-only ones take no space here, so
/// the scan didn't count them.
pub fn smaller_files(dir: &Path, named: &HashSet<String>) -> Vec<entries::Entry> {
    let mut v: Vec<_> = entries::list_dir(dir).unwrap_or_default().into_iter().filter(|e| !e.is_dir && !e.cloud && !named.contains(&e.name)).collect();
    v.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));
    v
}

/// Saved scans: one file per scanned folder in the config dir, written after
/// each scan and read when that folder is opened again. A saved scan is
/// shown at once and refreshed in the background.
fn cache_file(root: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    root.hash(&mut h);
    crate::settings::config_dir().join("scans").join(format!("{:016x}.bin", h.finish()))
}

/// Bump when ScanResult changes shape; older files are ignored.
const CACHE_VERSION: u32 = 6;

pub fn save_scan(r: &ScanResult) -> std::io::Result<()> {
    // One at a time: two of the same folder would write the same temporary file.
    static SAVING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = SAVING.lock().unwrap_or_else(|e| e.into_inner());
    let f = cache_file(&r.root);
    std::fs::create_dir_all(f.parent().unwrap())?;
    let tmp = f.with_extension("tmp");
    let bytes = bincode::serialize(&(CACHE_VERSION, r)).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, f)
}

pub fn load_scan(root: &Path) -> Option<ScanResult> {
    let bytes = std::fs::read(cache_file(root)).ok()?;
    let (v, r): (u32, ScanResult) = bincode::deserialize(&bytes).ok()?;
    (v == CACHE_VERSION && r.root == root).then_some(r)
}

/// The nearest saved scan of `p` or a folder above it whose tree holds
/// `p` (as a readable folder), and the names from its root down to `p`.
/// Only reads a scan file that exists.
pub fn load_scan_covering(p: &Path) -> Option<(ScanResult, Vec<String>)> {
    for a in p.ancestors() {
        if !cache_file(a).is_file() {
            continue;
        }
        let Some(r) = load_scan(a) else { continue };
        let Ok(rel) = p.strip_prefix(&r.root) else { continue };
        let names: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
        if r.tree.at(&names).is_some_and(|n| n.is_dir && !n.denied) {
            return Some((r, names));
        }
    }
    None
}

impl SpaceState {
    /// Show `p`: keep the current scan if it's of the same folder, else scan.
    pub fn open(&mut self, p: PathBuf, ctx: &egui::Context) {
        if self.target.as_ref() == Some(&p) && (self.result.is_some() || self.job.is_some() || self.loading.is_some()) {
            return;
        }
        self.switch_to(p, ctx);
    }

    /// Show `p`: a scan from earlier (this session or saved) at once, with a
    /// fresh scan running behind it; a scan from scratch otherwise.
    pub fn switch_to(&mut self, p: PathBuf, ctx: &egui::Context) {
        // A scan of the folder shown before mustn't land on this one.
        self.cancel();
        if let Some(r) = self.result.take() {
            self.cache.insert(r.root.clone(), r);
        }
        self.path.clear();
        self.target = Some(p.clone());
        match self.cache.remove(&p) {
            Some(r) => self.show_known(r, ctx),
            None => self.loading = Some(Loading::start(p, ctx)),
        }
    }

    /// An earlier scan: on screen at once, updated behind it if it's old.
    fn show_known(&mut self, r: Arc<ScanResult>, ctx: &egui::Context) {
        let age = history::now() - r.started;
        self.show(r, false, ctx);
        if age > 120 {
            self.rescan();
        }
    }

    /// Put a scan on screen (and remember it when it's new).
    fn show(&mut self, r: Arc<ScanResult>, fresh: bool, ctx: &egui::Context) {
        let (tx, rx) = channel();
        let (c, copy) = (ctx.clone(), r.clone());
        std::thread::spawn(move || {
            let cfg = crate::settings::config_dir();
            if fresh {
                history::record_scan(&cfg, &copy);
            }
            let root = copy.root.clone();
            drop(copy);
            let _ = tx.send((history::snapshots_for(&cfg, &root), history::drive_samples(&cfg)));
            c.request_repaint();
        });
        self.past_rx = Some(rx);
        if self.result.as_ref().is_none_or(|old| old.root != r.root) {
            self.snapshots.clear(); // another folder's
        }
        self.count_bin(ctx);
        self.tips = tips::plan(&r.analysis, self.recycle);
        // A refresh keeps you where you were on the map, if that's still there.
        if r.tree.at(&self.path).is_none() {
            self.path.clear();
        }
        self.gone.clear();
        self.partly.clear();
        (self.binned, self.freed) = (0, 0);
        self.stale = false;
        if let Some(old) = self.result.replace(r) {
            // Millions of nodes take a while to free.
            std::thread::spawn(move || drop(old));
        }
    }

    /// Looks at what's in the Recycle Bin, on a thread: every drive has one.
    pub fn count_bin(&mut self, ctx: &egui::Context) {
        let (tx, rx) = channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::fileops::recycle_bin_summary());
            c.request_repaint();
        });
        self.recycle_rx = Some(rx);
    }

    /// The bin is empty now.
    pub fn bin_emptied(&mut self) {
        self.freed += std::mem::take(&mut self.binned);
        self.recycle = None;
        self.recycle_rx = None;
        if let Some(r) = &self.result {
            self.tips = tips::plan(&r.analysis, None);
        }
    }

    /// How emptying the Recycle Bin went, once.
    pub fn bin_answer(&mut self) -> Option<Result<(), String>> {
        let r = match self.emptying.as_ref()?.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => return None,
            // It crashed: else it couldn't be asked for again.
            Err(TryRecvError::Disconnected) => Err("Couldn't empty the Recycle Bin: trees had a problem".into()),
        };
        self.emptying = None;
        Some(r)
    }

    /// Empty the Recycle Bin on a thread: it waits for every drive.
    pub fn empty_bin(&mut self, ctx: &egui::Context) {
        if self.emptying.is_some() {
            return;
        }
        let (tx, rx) = channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::fileops::empty_recycle_bin().map_err(|e| format!("{e:#}")));
            c.request_repaint();
        });
        self.emptying = Some(rx);
    }

    /// Update the scan: only folders that changed since the one on screen are
    /// read again (a full walk when there's none, or it's a week old).
    pub fn rescan(&mut self) {
        self.rescan_with(false);
    }

    /// Read every folder again, ignoring what the last scan knew.
    pub fn rescan_full(&mut self) {
        self.rescan_with(true);
    }

    fn rescan_with(&mut self, full: bool) {
        if let Some(j) = self.job.take() {
            j.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(t) = self.target.clone() {
            let prev = if full { None } else { self.result.as_ref().filter(|r| r.root == t).cloned() };
            self.job = Some(scan::start(t, prev));
            self.note = None;
        }
    }

    pub fn cancel(&mut self) {
        self.loading = None;
        if let Some(j) = self.job.take() {
            j.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub fn mark_stale(&mut self) {
        if self.result.is_some() {
            self.stale = true;
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        if let Some(r) = self.loading.as_ref().and_then(|l| l.take()) {
            self.loading = None;
            match r {
                Some(r) => self.show_known(Arc::new(r), ctx),
                None => self.rescan(),
            }
        }
        if let Some(Ok((snapshots, samples))) = self.past_rx.as_ref().map(|rx| rx.try_recv()) {
            self.past_rx = None;
            (self.snapshots, self.samples) = (snapshots, samples);
        }
        match self.recycle_rx.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(b)) => {
                self.recycle_rx = None;
                self.recycle = b;
                if let Some(r) = &self.result {
                    self.tips = tips::plan(&r.analysis, b);
                }
            }
            Some(Err(TryRecvError::Disconnected)) => self.recycle_rx = None,
            _ => {}
        }
        let Some(j) = &self.job else { return };
        if !j.done.load(Ordering::Acquire) {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
            return;
        }
        let r = j.result.lock().unwrap().take();
        self.job = None;
        match r {
            Some(r) => self.show(r, true, ctx),
            None if self.result.is_none() => self.note = Some("Scan stopped.".into()),
            None => {}
        }
    }

    /// The duplicate group `p` belongs to, in any scan this session.
    pub fn dupe_of(&self, p: &Path) -> Option<scan::Dupe> {
        self.result.iter().chain(self.cache.values()).flat_map(|r| r.analysis.dupes.iter()).find(|d| d.paths.iter().any(|x| x == p)).cloned()
    }

    /// The cleanup ideas without what has gone since the scan.
    pub fn live_tips(&self) -> Vec<Tip> {
        let live = |t: &Tip| {
            if t.items.is_empty() {
                return Some(t.clone());
            }
            let items: Vec<_> = t.items.iter().filter(|i| !self.gone.contains(&i.0)).map(|(p, b, why)| (p.clone(), b.saturating_sub(self.partly.get(p).copied().unwrap_or(0)), why.clone())).collect();
            let bytes = items.iter().map(|i| i.1).sum::<u64>().min(t.bytes);
            (!items.is_empty()).then(|| Tip { items, bytes, ..t.clone() })
        };
        self.tips.iter().filter_map(live).collect()
    }

    /// A recycle or delete has finished: takes out what has really gone, and
    /// nothing that was refused. True if anything went.
    pub fn job_done(&mut self, j: &crate::fileops::Progress, map: &mut crate::app::treemap::TreeMapUi) -> bool {
        let parts = j.emptied.lock().unwrap().clone();
        // What went from inside those is counted with them.
        let gone: Vec<PathBuf> = j.done.lock().unwrap().iter().map(|d| d.0.clone()).filter(|p| !parts.iter().any(|e| p.starts_with(&e.folder))).collect();
        map.forget(&gone, j.kind == crate::fileops::OpKind::Recycle, self);
        parts.iter().for_each(|e| self.emptied(e));
        !gone.is_empty() || parts.iter().any(|e| e.went > 0)
    }

    /// A part of a cache folder went to the Recycle Bin; the rest is in use.
    pub fn emptied(&mut self, e: &crate::fileops::Emptied) {
        if self.result.as_ref().is_some_and(|r| e.folder.starts_with(&r.root)) {
            self.binned += e.went;
            *self.partly.entry(e.folder.clone()).or_default() += e.went;
        }
    }

    /// Takes a path that's gone from these screens, and counts its size:
    /// to the Recycle Bin (`to_bin`) or as space that's back. Only for what
    /// has really gone.
    pub fn removed(&mut self, p: &Path, to_bin: bool) {
        self.gone.insert(p.to_path_buf());
        if let Some(r) = &mut self.result {
            if let Ok(rel) = p.strip_prefix(&r.root) {
                let names: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
                if let Some(n) = Arc::make_mut(r).tree.remove(&names) {
                    *(if to_bin { &mut self.binned } else { &mut self.freed }) += n;
                }
                // Don't leave the map drilled into something that's gone.
                if self.path.starts_with(&names) {
                    self.path.truncate(names.len().saturating_sub(1));
                }
            }
        }
    }
}

enum MapEvent {
    Drill(Vec<String>),
    Up,
    Recycle(Vec<String>),
    Reveal(Vec<String>),
    Open(Vec<String>),
    /// The files lumped together in this folder (or, past the map's depth, the folder itself).
    Smaller(Vec<String>, bool),
}

impl App {
    pub fn space_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let th = self.theme;
        ui.add_space(6.0);
        // Header: what's scanned, pick another, rescan.
        ui.horizontal(|ui| {
            ui.label(RichText::new("What's using space").size(19.0).strong().color(th.text));
            ui.add_space(10.0);
            let current = self.space.target.as_ref().map(|t| t.display().to_string()).unwrap_or_else(|| "Choose a drive".into());
            egui::ComboBox::from_id_salt("space-target").selected_text(truncate(&current, 48)).width(260.0).show_ui(ui, |ui| {
                for d in self.drives.clone() {
                    if ui.selectable_label(self.space.target.as_ref() == Some(&d.mount), format!("{}  ·  {}", d.label, if d.used().is_some() { format!("{} used", human_size(d.total - d.free)) } else { d.space_text() })).clicked() {
                        self.space.switch_to(d.mount.clone(), ui.ctx());
                    }
                }
                let here = self.tabs[self.active].back.last().and_then(|l| l.folder().map(Path::to_path_buf));
                for p in [dirs::home_dir(), dirs::download_dir(), here].into_iter().flatten() {
                    if ui.selectable_label(false, p.display().to_string()).clicked() {
                        self.space.switch_to(p.clone(), ui.ctx());
                    }
                }
            });
            if self.space.job.is_none() && self.space.loading.is_none() && self.space.target.is_some() {
                let r = ui.button("Scan again").on_hover_text("Reads only the folders that changed since the last scan.
Shift+click reads everything again.");
                if r.clicked() {
                    if ui.input(|i| i.modifiers.shift) {
                        self.space.rescan_full();
                    } else {
                        self.space.rescan();
                    }
                }
            }
            if let Some(j) = &self.space.job {
                if self.space.result.is_some() {
                    // Showing the saved scan while a fresh one runs.
                    ui.spinner();
                    let when = self.space.result.as_ref().map(|r| ago(r.started)).unwrap_or_default();
                    ui.label(RichText::new(format!("Showing the scan from {when}; updating… {} files", j.files.load(Ordering::Relaxed))).color(th.text_weak).small());
                }
            } else if self.space.stale {
                ui.label(RichText::new("Files changed since this scan").color(th.warn).small());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Back to files").clicked() {
                    self.tab().view = crate::tab::TabView::Files;
                }
            });
        });
        ui.add_space(8.0);

        if let Some(j) = self.space.job.clone() {
            if self.space.result.is_none() {
                scanning_card(ui, &th, &j, &mut self.space);
                return;
            }
        }
        if self.space.loading.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Opening the last scan…").color(th.text_weak));
            });
            return;
        }
        if self.space.result.is_none() {
            self.space_intro(ui);
            return;
        }
        self.summary_strip(ui);
        ui.add_space(8.0);
        // Section switcher.
        ui.horizontal(|ui| {
            for (t, label) in [(SpaceTab::Map, "Map"), (SpaceTab::Using, "By type"), (SpaceTab::Time, "Over time"), (SpaceTab::Clean, "Get space back"), (SpaceTab::Largest, "Largest files")] {
                let on = self.space.tab == t;
                let text = if t == SpaceTab::Clean {
                    let total: u64 = self.space.live_tips().iter().map(|x| x.bytes).sum();
                    if total > 0 { format!("{label}  ·  {}", human_size(total)) } else { label.to_string() }
                } else {
                    label.to_string()
                };
                let b = egui::Button::new(RichText::new(text).color(if on { Color32::WHITE } else { th.text })).fill(if on { th.accent } else { th.card }).corner_radius(14.0).min_size(vec2(0.0, 28.0));
                if ui.add(b).clicked() {
                    self.space.tab = t;
                }
            }
        });
        ui.add_space(10.0);
        match self.space.tab {
            SpaceTab::Map => self.map_tab(ui),
            SpaceTab::Using => self.using_tab(ui),
            SpaceTab::Time => self.time_tab(ui),
            SpaceTab::Clean => self.clean_tab(ui),
            SpaceTab::Largest => self.largest_tab(ui, ctx),
        }
    }

    fn space_intro(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        if let Some(n) = &self.space.note {
            ui.label(RichText::new(n).color(th.text_weak));
            ui.add_space(6.0);
        }
        ui.label(RichText::new("Pick a drive to see where its space goes: a map of every folder, what kinds of files fill it, how it grew, and what you could clear out.").color(th.text_weak));
        ui.add_space(12.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(12.0, 12.0);
            for d in self.drives.clone() {
                let (rect, resp) = ui.allocate_exact_size(vec2(260.0, 120.0), Sense::click());
                ui.painter().rect_filled(rect, CornerRadius::same(14), if resp.hovered() { th.hover } else { th.card });
                let used = d.used().unwrap_or(0.0);
                let c = rect.left_center() + vec2(52.0, 0.0);
                donut(ui.painter(), c, 34.0, 10.0, used, if used > 0.9 { th.danger } else { th.accent }, th.line);
                ui.painter().text(c, Align2::CENTER_CENTER, d.used().map_or(String::new(), |u| format!("{:.0}%", u * 100.0)), FontId::proportional(13.0), th.text);
                let x = rect.left() + 104.0;
                ui.painter().text(pos2(x, rect.top() + 36.0), Align2::LEFT_CENTER, truncate(&d.label, 20), FontId::proportional(14.5), th.text);
                if d.used().is_some() {
                    ui.painter().text(pos2(x, rect.top() + 60.0), Align2::LEFT_CENTER, format!("{} used", human_size(d.total - d.free)), FontId::proportional(12.5), th.text_weak);
                    ui.painter().text(pos2(x, rect.top() + 80.0), Align2::LEFT_CENTER, format!("{} free", human_size(d.free)), FontId::proportional(12.5), th.text_faint);
                } else {
                    let at = Rect::from_min_max(pos2(x, rect.top() + 52.0), rect.max - vec2(8.0, 8.0));
                    let g = ui.painter().layout(d.space_text(), FontId::proportional(12.5), th.text_weak, at.width());
                    ui.painter().galley(at.min, g, th.text_weak);
                }
                if resp.clicked() {
                    self.space.switch_to(d.mount.clone(), ui.ctx());
                }
            }
        });
    }

    fn summary_strip(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        let r = self.space.result.as_ref().unwrap();
        let mut copied = None;
        egui::Frame::new().fill(th.card).corner_radius(12).inner_margin(egui::Margin::symmetric(16, 12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                stat(ui, &th, "Scanned", &human_size(r.tree.size));
                stat(ui, &th, "Files", &group(r.tree.files));
                // As it is now, not when it was scanned.
                let now = self.drives.iter().filter(|d| r.root.starts_with(&d.mount)).max_by_key(|d| d.mount.as_os_str().len()).map(|d| (d.total, d.free));
                if let Some((cap, free)) = r.volume.map(|v| now.unwrap_or(v)) {
                    stat(ui, &th, "Drive free", &format!("{} of {}", human_size(free), human_size(cap)));
                }
                if self.space.binned > 0 {
                    stat(ui, &th, "In the Recycle Bin (empty it to get this back)", &human_size(self.space.binned));
                }
                if self.space.freed > 0 {
                    stat(ui, &th, "Cleared here", &human_size(self.space.freed));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(w) = agentcopy::buttons(ui, th.text_faint) {
                        copied = Some(agentcopy::copy(ui.ctx(), &agentcopy::space_summary(r), w));
                    }
                    let how = if r.reused > 0 {
                        format!("updated {} in {:.1} s: {} of {} folders read again", ago(r.started), r.seconds, r.read, r.read + r.reused)
                    } else {
                        format!("scanned {} in {:.1} s", ago(r.started), r.seconds)
                    };
                    ui.label(RichText::new(how).color(th.text_faint).small())
                        .on_hover_text(format!("Last full read of every folder: {}. Shift+click Scan again to do one now.", ago(r.full)));
                    if r.unsure > 0 {
                        ui.label(RichText::new(format!("{} file{} may count too much", r.unsure, if r.unsure == 1 { "" } else { "s" })).color(th.warn).small())
                            .on_hover_text("Windows didn't say how much room they take, or whether they're counted under another name too. Their whole length is counted.");
                    }
                    if r.names_unasked {
                        ui.label(RichText::new("hard links not checked").color(th.text_faint).small())
                            .on_hover_text("Over the network, trees can't tell whether a file has more than one name (hard links). Such a file counts once for each name, so folders can look bigger than they are.");
                    }
                });
            });
            if let Some((cap, free)) = r.volume {
                ui.add_space(8.0);
                // Capacity bar: what this scan found, by category, then the rest of the used space, then free.
                let (bar, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 12.0), Sense::hover());
                ui.painter().rect_filled(bar, CornerRadius::same(6), th.line);
                let used = cap.saturating_sub(free);
                let used_w = bar.width() * (used as f32 / cap.max(1) as f32);
                let used_r = Rect::from_min_size(bar.min, vec2(used_w, bar.height()));
                ui.painter().rect_filled(used_r, CornerRadius::same(6), th.text_faint.gamma_multiply(0.6));
                let mut cats: Vec<(&str, u64)> = r.analysis.cats.iter().map(|(k, v)| (k.as_str(), v.0)).filter(|c| c.1 > 0).collect();
                cats.sort_by_key(|c| std::cmp::Reverse(c.1));
                let px_per_byte = bar.width() / cap.max(1) as f32;
                let mut x = bar.left();
                let mut hover_text = None;
                let pointer = ui.ctx().pointer_latest_pos().filter(|_| resp.hovered());
                for (id, b) in cats {
                    let w = (b as f32 * px_per_byte).max(1.0);
                    let seg = Rect::from_min_size(pos2(x, bar.top()), vec2(w, bar.height()));
                    ui.painter().rect_filled(seg, CornerRadius::ZERO, category_color(id, th.dark));
                    if pointer.is_some_and(|p| seg.contains(p)) {
                        hover_text = Some(format!("{}: {}", cat_label(id), human_size(b)));
                    }
                    x += w;
                }
                if hover_text.is_none() {
                    if let Some(p) = pointer {
                        hover_text = Some(if p.x <= used_r.right() { format!("Used: {}", human_size(used)) } else { format!("Free: {}", human_size(free)) });
                    }
                }
                if let Some(t) = hover_text {
                    resp.on_hover_text_at_pointer(t);
                }
            }
        });
        if let Some(msg) = copied {
            self.toast(msg);
        }
    }

    // ------------------------------------------------------------ map

    fn map_tab(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        let mut events = Vec::new();
        {
            let r = self.space.result.as_ref().unwrap();
            let Some(node) = r.tree.at(&self.space.path) else {
                self.space.path.clear();
                return;
            };
            // Breadcrumb.
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let root_name = r.tree.name.clone();
                if ui.add(egui::Button::new(RichText::new(root_name).color(if self.space.path.is_empty() { th.text } else { th.accent })).frame(false)).clicked() {
                    events.push(MapEvent::Drill(Vec::new()));
                }
                for (i, n) in self.space.path.iter().enumerate() {
                    ui.label(RichText::new("›").color(th.text_faint));
                    let last = i + 1 == self.space.path.len();
                    if ui.add(egui::Button::new(RichText::new(n).color(if last { th.text } else { th.accent })).frame(false)).clicked() {
                        events.push(MapEvent::Drill(self.space.path[..=i].to_vec()));
                    }
                }
            });
            ui.add_space(6.0);
            let avail = ui.available_size();
            let size = avail.y.min(avail.x * 0.5).clamp(220.0, 720.0);
            ui.horizontal_top(|ui| {
                let (rect, resp) = ui.allocate_exact_size(vec2(size, size), Sense::click());
                sunburst(ui, &th, node, &self.space.path, rect, &resp, &mut events);
                ui.add_space(14.0);
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    children_list(ui, &th, node, &self.space.path, &mut events);
                });
            });
        }
        for e in events {
            let root = self.space.result.as_ref().unwrap().root.clone();
            let join = |names: &[String]| names.iter().fold(root.clone(), |p, n| p.join(n));
            match e {
                MapEvent::Drill(p) => self.space.path = p,
                MapEvent::Up => {
                    self.space.path.pop();
                }
                MapEvent::Recycle(names) => {
                    let p = join(&names);
                    self.actions.push(Action::Recycle(vec![p]));
                }
                MapEvent::Reveal(names) => self.actions.push(Action::Reveal(join(&names))),
                MapEvent::Open(names) => self.actions.push(Action::Open(join(&names))),
                MapEvent::Smaller(names, true) => self.actions.push(Action::OpenNewTab(join(&names))),
                MapEvent::Smaller(names, false) => {
                    let Some(n) = self.space.result.as_ref().and_then(|r| r.tree.at(&names)) else { continue };
                    let named: HashSet<String> = n.children.iter().filter(|c| !c.is_dir && !c.aggregate).map(|c| c.name.clone()).collect();
                    let (dir, title) = (join(&names), format!("Smaller files in {}", n.name));
                    let (tx, rx) = channel();
                    let c = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let _ = tx.send((title, smaller_files(&dir, &named)));
                        c.request_repaint();
                    });
                    self.space.small = Some(rx);
                }
            }
        }
    }

    // ------------------------------------------------------------ by type

    fn using_tab(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        let r = self.space.result.as_ref().unwrap();
        let mut cats: Vec<(&str, u64, u64)> = r.analysis.cats.iter().map(|(k, v)| (k.as_str(), v.0, v.1)).filter(|c| c.1 > 0).collect();
        cats.sort_by_key(|c| std::cmp::Reverse(c.1));
        let total: u64 = cats.iter().map(|c| c.1).sum::<u64>().max(1);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
            let mut x = bar.left();
            for (id, b, _) in &cats {
                let w = bar.width() * (*b as f32 / total as f32);
                ui.painter().rect_filled(Rect::from_min_size(pos2(x, bar.top()), vec2(w, bar.height())), CornerRadius::same(3), category_color(id, th.dark));
                x += w;
            }
            ui.add_space(12.0);
            ui.columns(2, |cols| {
                let ui = &mut cols[0];
                ui.label(RichText::new("Categories").strong().color(th.text));
                ui.add_space(4.0);
                for (id, b, files) in &cats {
                    ui.horizontal(|ui| {
                        let (d, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                        ui.painter().circle_filled(d.center(), 5.0, category_color(id, th.dark));
                        ui.label(RichText::new(cat_label(id)).color(th.text));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(RichText::new(format!("{:.0}%", *b as f64 * 100.0 / total as f64)).color(th.text_faint).small());
                            ui.label(RichText::new(format!("{} files", group(*files))).color(th.text_faint).small());
                            ui.label(RichText::new(human_size(*b)).color(th.text_weak));
                        });
                    });
                    ui.add_space(2.0);
                }
                let ui = &mut cols[1];
                ui.label(RichText::new("File types").strong().color(th.text));
                ui.add_space(4.0);
                let top = r.analysis.exts.first().map(|e| e.1).unwrap_or(1).max(1);
                for (ext, b, files) in r.analysis.exts.iter().take(16) {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(if ext.is_empty() { "(none)".into() } else { format!(".{ext}") }).color(th.text).monospace());
                        let (br, _) = ui.allocate_exact_size(vec2((ui.available_width() - 150.0).max(40.0), 8.0), Sense::hover());
                        ui.painter().rect_filled(Rect::from_min_size(br.min, vec2(br.width() * (*b as f32 / top as f32), 8.0)), CornerRadius::same(4), th.accent.gamma_multiply(0.7));
                        ui.label(RichText::new(format!("{}  ·  {}", human_size(*b), group(*files))).color(th.text_weak).small());
                    });
                }
            });
        });
    }

    // ------------------------------------------------------------ over time

    fn time_tab(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        let r = self.space.result.as_ref().unwrap();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            // Added by month (file dates).
            ui.label(RichText::new("Added by month").strong().color(th.text));
            ui.label(RichText::new("By each file's date, so it shows when today's files arrived (things since deleted don't show).").color(th.text_faint).small());
            ui.add_space(6.0);
            let keys = history::month_keys(24);
            let (rows, older) = history::month_series(&r.analysis.months, &keys);
            month_chart(ui, &th, &keys, &rows);
            if older > 0 {
                ui.label(RichText::new(format!("Older than two years: {}", human_size(older))).color(th.text_faint).small());
            }
            let big = history::big_months(&keys, &rows, 5 * 1024 * 1024 * 1024);
            if !big.is_empty() {
                ui.add_space(6.0);
                for (k, b, top) in big {
                    ui.label(RichText::new(format!("{}: {} added, mostly {}", month_label(&k, true), human_size(b), cat_label(&top).to_lowercase())).color(th.text_weak));
                }
            }
            ui.add_space(18.0);
            // Since the last scan.
            ui.label(RichText::new("Since the last scan").strong().color(th.text));
            ui.add_space(4.0);
            let n = self.space.snapshots.len();
            if n >= 2 {
                let d = history::delta(&self.space.snapshots[n - 2], &self.space.snapshots[n - 1]);
                ui.label(RichText::new(format!("{} {} since {}", if d.total >= 0 { "Grew" } else { "Shrank" }, human_size(d.total.unsigned_abs()), ago(d.from))).color(if d.total > 0 { th.warn } else { th.good }));
                ui.add_space(4.0);
                for (f, ch) in d.folders.iter().take(10) {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("{}{}", if *ch >= 0 { "+" } else { "−" }, human_size(ch.unsigned_abs()))).color(if *ch > 0 { th.warn } else { th.good }).monospace());
                        ui.label(RichText::new(f).color(th.text_weak));
                    });
                }
                if !d.cats.is_empty() {
                    ui.add_space(4.0);
                    let parts: Vec<String> = d.cats.iter().take(5).map(|(c, ch)| format!("{} {}{}", cat_label(c), if *ch >= 0 { "+" } else { "−" }, human_size(ch.unsigned_abs()))).collect();
                    ui.label(RichText::new(parts.join("   ")).color(th.text_faint).small());
                }
            } else {
                ui.label(RichText::new("Scan this again another day to see what grew and what shrank.").color(th.text_faint));
            }
            ui.add_space(18.0);
            // Drive used space from the hourly samples.
            let mount = self.drives.iter().filter(|d| r.root.starts_with(&d.mount)).max_by_key(|d| d.mount.as_os_str().len()).map(|d| d.mount.to_string_lossy().into_owned());
            ui.label(RichText::new("Used space on this drive").strong().color(th.text));
            ui.add_space(4.0);
            let series = mount.as_deref().map(|m| history::used_series(&self.space.samples, m)).unwrap_or_default();
            if series.len() >= 2 {
                line_chart(ui, &th, &series);
                for (at, ch) in history::big_changes(&series, 10 * 1024 * 1024 * 1024).iter().rev().take(6) {
                    ui.label(RichText::new(format!("{}: {}{}", ago(*at), if *ch >= 0 { "+" } else { "−" }, human_size(ch.unsigned_abs()))).color(th.text_weak).small());
                }
            } else {
                ui.label(RichText::new("trees notes every drive's used space once an hour while it's open; this line fills in over the coming days.").color(th.text_faint));
            }
        });
    }

    // ------------------------------------------------------------ clean up

    /// True when it's clicked. While the item is on its way it can't be.
    fn recycle_button(&self, ui: &mut egui::Ui, p: &Path) -> bool {
        let moving = self.space.moving.contains(p);
        ui.add_enabled(!moving, egui::Button::new(if moving { "Moving…" } else { "Recycle" }).small()).clicked()
    }

    fn clean_tab(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        let tips = self.space.live_tips();
        let mut recycle: Vec<PathBuf> = Vec::new();
        let mut reveal: Option<PathBuf> = None;
        let root = self.space.result.as_ref().map(|r| r.root.clone()).unwrap_or_default();
        let mut copied = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Ideas, biggest first").color(th.text_weak).small().strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(w) = agentcopy::buttons(ui, th.text_faint) {
                        copied = Some(agentcopy::copy(ui.ctx(), &agentcopy::cleanup_tips(&root, &tips), w));
                    }
                });
            });
            ui.add_space(4.0);
            if tips.is_empty() {
                ui.label(RichText::new("Nothing obvious to clear out here. Check the map and the largest files for big things you no longer need.").color(th.text_weak));
            }
            for t in &tips {
                let items: Vec<&(PathBuf, u64, String)> = t.items.iter().collect();
                egui::Frame::new().fill(th.card).corner_radius(12).inner_margin(14).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&t.title).size(15.0).strong().color(th.text));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(RichText::new(format!("{}{}", if t.estimate { "≈ " } else { "" }, human_size(t.bytes))).size(15.0).color(th.accent));
                        });
                    });
                    ui.label(RichText::new(&t.detail).color(th.text_weak));
                    ui.label(RichText::new(&t.how).color(th.text_faint).small());
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if t.id == "recycle" {
                            if ui.button("Empty Recycle Bin").clicked() {
                                self.confirm = Some(Confirm::EmptyBin);
                            }
                            if ui.button("Open it").clicked() {
                                if let Some(f) = crate::shell::trash_folder() {
                                    self.actions.push(Action::Open(f));
                                } else {
                                    let _ = crate::shell::open_recycle_bin();
                                }
                            }
                        }
                        if !items.is_empty() {
                            let open = self.space.open_tip == Some(t.id);
                            if ui.button(if open { "Hide list".to_string() } else { format!("Review {}", items.len()) }).clicked() {
                                self.space.open_tip = if open { None } else { Some(t.id) };
                            }
                            if t.bulk_ok && ui.button(format!("Recycle all {}", items.len())).on_hover_text("Moves them to the Recycle Bin, so this can be undone").clicked() {
                                recycle.extend(items.iter().map(|i| i.0.clone()));
                            }
                        }
                    });
                    if self.space.open_tip == Some(t.id) && t.id == "dupes" {
                        // One group per file: every copy listed, and a way to see them side by side.
                        ui.add_space(6.0);
                        let mut groups: Vec<(String, u64, Vec<PathBuf>)> = Vec::new();
                        for (p, b, _) in &items {
                            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            match groups.last_mut() {
                                Some(g) if g.0 == name && g.1 == *b => g.2.push(p.clone()),
                                _ => groups.push((name, *b, vec![p.clone()])),
                            }
                        }
                        for (name, b, paths) in groups.iter().take(100) {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(name).strong().color(th.text));
                                ui.label(RichText::new(format!("{} × {} copies", human_size(*b), paths.len())).color(th.text_weak));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("Show all copies").on_hover_text("Opens a tab listing every copy, with previews").clicked() {
                                        self.actions.push(Action::ShowFiles { title: format!("copies of {name}"), paths: paths.clone() });
                                    }
                                });
                            });
                            for p in paths {
                                ui.horizontal(|ui| {
                                    ui.add_space(14.0);
                                    let shown = p.parent().map(|d| d.display().to_string()).unwrap_or_default();
                                    let r = ui.add(egui::Label::new(RichText::new(truncate(&shown, 90)).color(th.text_weak)).sense(Sense::click())).on_hover_text(p.display().to_string());
                                    if crate::clickguard::double_clicked(&r, ("copies", p)) {
                                        reveal = Some(p.clone());
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if self.recycle_button(ui, p) {
                                            recycle.push(p.clone());
                                        }
                                        if ui.small_button("Show").clicked() {
                                            reveal = Some(p.clone());
                                        }
                                    });
                                });
                            }
                            ui.add_space(6.0);
                        }
                    } else if self.space.open_tip == Some(t.id) {
                        ui.add_space(6.0);
                        for i in items.iter().take(200) {
                            let (p, _, note) = i;
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(human_size(i.1)).color(th.text_weak).monospace());
                                let name = p.display().to_string();
                                let r = ui.add(egui::Label::new(RichText::new(truncate(&name, 90)).color(th.text)).sense(Sense::click())).on_hover_text(&name);
                                if crate::clickguard::double_clicked(&r, ("tip-item", p)) {
                                    reveal = Some(p.clone());
                                }
                                if !note.is_empty() {
                                    ui.label(RichText::new(note).color(th.text_faint).small());
                                }
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if self.recycle_button(ui, p) {
                                        recycle.push(p.clone());
                                    }
                                    if ui.small_button("Show").clicked() {
                                        reveal = Some(p.clone());
                                    }
                                });
                            });
                        }
                    }
                });
                ui.add_space(10.0);
            }
        });
        if let Some(msg) = copied {
            self.toast(msg);
        }
        if let Some(p) = reveal {
            self.actions.push(Action::Reveal(p));
        }
        if !recycle.is_empty() {
            self.actions.push(Action::Recycle(recycle));
        }
    }

    // ------------------------------------------------------------ largest files

    fn largest_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let th = self.theme;
        let list: Vec<(u64, PathBuf, String)> = self.space.result.as_ref().unwrap().analysis.largest.iter().filter(|x| !self.space.gone.contains(&x.1)).cloned().collect();
        let mut recycle = None;
        let mut popup = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, 34.0, list.len(), |ui, range| {
            for i in range {
                let (b, p, cat) = &list[i];
                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
                if resp.hovered() {
                    ui.painter().rect_filled(r, CornerRadius::same(6), th.hover);
                }
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let ext = entries::ext_of(&name);
                let kind = entries::kind_at(p, &name, &ext, false);
                icons::file(ui.painter(), Rect::from_min_size(r.min + vec2(8.0, 7.0), vec2(16.0, 20.0)), kind, &ext, th.dark);
                ui.painter().text(pos2(r.left() + 34.0, r.top() + 11.0), Align2::LEFT_CENTER, truncate(&name, 70), FontId::proportional(13.0), th.text);
                let folder = p.parent().map(|x| x.display().to_string()).unwrap_or_default();
                ui.painter().text(pos2(r.left() + 34.0, r.top() + 25.0), Align2::LEFT_CENTER, truncate(&folder, 90), FontId::proportional(11.0), th.text_faint);
                ui.painter().text(pos2(r.right() - 10.0, r.center().y), Align2::RIGHT_CENTER, human_size(*b), FontId::proportional(13.0), th.text_weak);
                let chip = cat_label(cat);
                let cx = r.right() - 110.0;
                ui.painter().circle_filled(pos2(cx - 8.0, r.center().y), 4.0, category_color(cat, th.dark));
                ui.painter().text(pos2(cx, r.center().y), Align2::LEFT_CENTER, chip, FontId::proportional(11.0), th.text_faint);
                if kind == entries::Kind::Video && resp.hovered() && self.hover.is_some() {
                    self.hover_wanted = Some(p.clone());
                    popup = Some((p.clone(), r.left_bottom() + vec2(60.0, 2.0)));
                }
                if crate::clickguard::double_clicked(&resp, ("largest", p)) {
                    self.actions.push(Action::Open(p.clone()));
                }
                if resp.secondary_clicked() && ctx.input(|i| i.modifiers.shift) {
                    self.actions.push(Action::Info(p.clone()));
                }
                let p2 = p.clone();
                resp.context_menu(|ui| {
                    if ui.button("Open").clicked() {
                        self.actions.push(Action::Open(p2.clone()));
                        ui.close_menu();
                    }
                    if ui.button("Show in folder").clicked() {
                        self.actions.push(Action::Reveal(p2.clone()));
                        ui.close_menu();
                    }
                    if ui.button("Info").clicked() {
                        self.actions.push(Action::Info(p2.clone()));
                        ui.close_menu();
                    }
                    if ui.button("Recycle").clicked() {
                        recycle = Some(p2.clone());
                        ui.close_menu();
                    }
                });
            }
        });
        if let Some(p) = recycle {
            self.actions.push(Action::Recycle(vec![p]));
        }
        if let Some((p, at)) = popup {
            let at = ctx.pointer_latest_pos().map(|m| pos2(m.x + 18.0, at.y)).unwrap_or(at);
            self.hover_popup(ctx, &p, at);
        }
    }
}

// ------------------------------------------------------------ pieces

fn scanning_card(ui: &mut egui::Ui, th: &Theme, j: &ScanJob, state: &mut SpaceState) {
    egui::Frame::new().fill(th.card).corner_radius(14).inner_margin(20).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(RichText::new(format!("Scanning {}", j.root.display())).size(15.0).color(th.text));
        });
        ui.add_space(8.0);
        let files = j.files.load(Ordering::Relaxed);
        let bytes = j.bytes.load(Ordering::Relaxed);
        let secs = j.started.elapsed().as_secs_f64();
        ui.label(RichText::new(format!("{} files  ·  {}  ·  {:.0} s", group(files), human_size(bytes), secs)).color(th.text_weak));
        let cur = j.current.lock().unwrap().clone();
        ui.label(RichText::new(truncate(&cur, 110)).color(th.text_faint).small());
        // Worked out by the scan: asking Windows here stops the window while drives wake up.
        if let Some((cap, free)) = j.volume.get().copied().flatten() {
            let used = cap.saturating_sub(free).max(1);
            ui.add_space(6.0);
            ui.add(egui::ProgressBar::new((bytes as f32 / used as f32).min(0.99)).desired_height(6.0).corner_radius(3.0));
        }
        ui.add_space(8.0);
        if ui.button("Stop").clicked() {
            state.cancel();
        }
    });
}

fn stat(ui: &mut egui::Ui, th: &Theme, label: &str, value: &str) {
    ui.vertical(|ui| {
        ui.label(RichText::new(label).color(th.text_faint).small());
        ui.label(RichText::new(value).size(16.0).color(th.text));
    });
    ui.add_space(22.0);
}

pub fn cat_label(id: &str) -> String {
    CATEGORIES.iter().find(|c| c.0 == id).map(|c| c.1.to_string()).unwrap_or_else(|| id.to_string())
}

fn group(n: u64) -> String {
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

fn ago(at: i64) -> String {
    let d = history::now() - at;
    match d {
        d if d < 90 => "just now".into(),
        d if d < 3600 * 2 => format!("{} minutes ago", d / 60),
        d if d < 86400 * 2 => format!("{} hours ago", d / 3600),
        d => format!("{} days ago", d / 86400),
    }
}

fn month_label(key: &str, long: bool) -> String {
    let (y, m) = key.split_once('-').unwrap_or((key, "1"));
    let m: usize = m.parse().unwrap_or(1);
    const SHORT: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    const LONG: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let name = if long { LONG } else { SHORT }[(m.max(1) - 1).min(11)];
    if long { format!("{name} {y}") } else { format!("{name} {}", &y[y.len().saturating_sub(2)..]) }
}

fn donut(p: &egui::Painter, c: Pos2, r: f32, w: f32, frac: f32, fg: Color32, bg: Color32) {
    let mut m = Mesh::default();
    annulus(&mut m, c, r - w, r, 0.0, TAU, bg);
    annulus(&mut m, c, r - w, r, -PI / 2.0, -PI / 2.0 + TAU * frac.clamp(0.0, 1.0), fg);
    p.add(m);
}

/// An annular sector from angle `a0` to `a1` (radians, 0 = 3 o'clock, clockwise on screen).
pub(crate) fn annulus(m: &mut Mesh, c: Pos2, r0: f32, r1: f32, a0: f32, a1: f32, col: Color32) {
    let steps = (((a1 - a0).abs() * r1 / 3.0).ceil() as usize).clamp(1, 256);
    let base = m.vertices.len() as u32;
    for i in 0..=steps {
        let a = a0 + (a1 - a0) * i as f32 / steps as f32;
        let (s, co) = a.sin_cos();
        m.colored_vertex(pos2(c.x + co * r0, c.y + s * r0), col);
        m.colored_vertex(pos2(c.x + co * r1, c.y + s * r1), col);
    }
    for i in 0..steps as u32 {
        let k = base + i * 2;
        m.add_triangle(k, k + 1, k + 2);
        m.add_triangle(k + 1, k + 3, k + 2);
    }
}

const RINGS: usize = 4;

/// The sunburst: the current folder in the middle, four rings of what's inside.
fn sunburst(ui: &mut egui::Ui, th: &Theme, node: &Node, path: &[String], rect: Rect, resp: &egui::Response, events: &mut Vec<MapEvent>) {
    let c = rect.center();
    let outer = rect.width() / 2.0 - 4.0;
    let hole = outer * 0.3;
    let ring_w = (outer - hole) / RINGS as f32;
    let pointer = ui.ctx().pointer_latest_pos().filter(|p| resp.hovered() && rect.contains(*p));
    let (pr, pa) = pointer
        .map(|p| {
            let d = p - c;
            let mut a = d.y.atan2(d.x) + PI / 2.0;
            if a < 0.0 {
                a += TAU;
            }
            (d.length(), a)
        })
        .unwrap_or((-1.0, 0.0));
    let mut mesh = Mesh::default();
    let mut hovered: Option<(Vec<String>, String, u64, u64, bool, bool)> = None; // (.., folder, lumped or unseen)
    let total = node.size.max(1) as f64;

    #[allow(clippy::too_many_arguments)]
    fn ring(
        n: &Node,
        depth: usize,
        a0: f64,
        span: f64,
        hue: Option<usize>,
        names: &mut Vec<String>,
        geo: (Pos2, f32, f32),
        th: &Theme,
        mesh: &mut Mesh,
        pointer: (f32, f32),
        hovered: &mut Option<(Vec<String>, String, u64, u64, bool, bool)>,
    ) {
        let (c, hole, ring_w) = geo;
        let mut a = a0;
        let size = n.size.max(1) as f64;
        for (i, ch) in n.children.iter().enumerate() {
            let s = span * ch.size as f64 / size;
            if s < 0.004 {
                break; // sorted biggest first: the rest are slivers
            }
            let h = hue.unwrap_or(i);
            let r0 = hole + ring_w * depth as f32 + 1.0;
            let r1 = r0 + ring_w - 2.0;
            let pad = (0.6 / r1 as f64).min(s * 0.25);
            let (sa, sb) = ((a + pad) as f32, (a + s - pad) as f32);
            names.push(ch.name.clone());
            let hit = pointer.0 >= r0 && pointer.0 <= r1 && (pointer.1 as f64) >= a && (pointer.1 as f64) < a + s;
            let mut col = if ch.unseen || ch.aggregate { if th.dark { Color32::from_gray(70) } else { Color32::from_gray(200) } } else { th.ring(h, 7, depth) };
            if !ch.is_dir && !ch.aggregate && !ch.unseen {
                col = col.gamma_multiply(0.82);
            }
            if hit {
                col = col.lerp_to_gamma(Color32::WHITE, 0.3);
                *hovered = Some((names.clone(), ch.name.clone(), ch.size, ch.files, ch.is_dir, ch.aggregate || ch.unseen));
            }
            annulus(mesh, c, r0, r1, sa - PI / 2.0, sb - PI / 2.0, col);
            if ch.is_dir && depth + 1 < RINGS && !ch.children.is_empty() {
                ring(ch, depth + 1, a, s, Some(h), names, geo, th, mesh, pointer, hovered);
            }
            names.pop();
            a += s;
        }
    }
    let mut names = Vec::new();
    ring(node, 0, 0.0, std::f64::consts::TAU, None, &mut names, (c, hole, ring_w), th, &mut mesh, (pr, pa), &mut hovered);
    ui.painter().add(mesh);
    // Center: this folder, click to go up.
    let center_hover = pr >= 0.0 && pr < hole;
    ui.painter().circle_filled(c, hole - 2.0, if center_hover && !path.is_empty() { th.hover } else { th.card });
    ui.painter().text(c - vec2(0.0, 10.0), Align2::CENTER_CENTER, truncate(&node.name, 18), FontId::proportional(13.5), th.text);
    ui.painter().text(c + vec2(0.0, 10.0), Align2::CENTER_CENTER, human_size(node.size), FontId::proportional(16.0), th.text);
    if !path.is_empty() {
        ui.painter().text(c + vec2(0.0, 30.0), Align2::CENTER_CENTER, "click to go up", FontId::proportional(10.5), th.text_faint);
    }
    if let Some((rel, name, size, files, is_dir, special)) = &hovered {
        let pct = *size as f64 * 100.0 / total;
        let text = format!("{name}\n{}  ·  {pct:.1}%{}", human_size(*size), if *is_dir { format!("\n{} files", group(*files)) } else { String::new() });
        resp.clone().on_hover_text_at_pointer(text);
        let full: Vec<String> = path.iter().cloned().chain(rel.iter().cloned()).collect();
        if resp.clicked() && *special && !files_unseen(node, rel) {
            let deeper = node.at(rel).is_some_and(|n| is_deeper(n));
            events.push(MapEvent::Smaller(full[..full.len() - 1].to_vec(), deeper));
        }
        if resp.clicked() && *is_dir && !special {
            events.push(MapEvent::Drill(full.clone()));
        }
        if crate::clickguard::double_clicked(&resp, ("sunburst", &full)) && !is_dir && !special {
            events.push(MapEvent::Open(full.clone()));
        }
        if resp.secondary_clicked() && !special {
            events.push(MapEvent::Reveal(full));
        }
    } else if center_hover && resp.clicked() && !path.is_empty() {
        events.push(MapEvent::Up);
    }
}

/// The stand-in for folders too deep for the map (not a folder's small files).
fn is_deeper(n: &Node) -> bool {
    n.aggregate && n.name.contains(" deeper folder")
}

fn files_unseen(node: &Node, rel: &[String]) -> bool {
    node.at(rel).is_none_or(|n| n.unseen)
}

fn children_list(ui: &mut egui::Ui, th: &Theme, node: &Node, path: &[String], events: &mut Vec<MapEvent>) {
    let top = node.children.first().map(|c| c.size).unwrap_or(1).max(1);
    let total = node.size.max(1);
    egui::ScrollArea::vertical().auto_shrink([false, false]).id_salt("map-list").show_rows(ui, 34.0, node.children.len(), |ui, range| {
        for i in range {
            let ch = &node.children[i];
            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
            if resp.hovered() {
                ui.painter().rect_filled(r, CornerRadius::same(6), th.hover);
            }
            let ir = Rect::from_min_size(r.min + vec2(6.0, 8.0), vec2(18.0, 18.0));
            let col = if ch.unseen || ch.aggregate { th.text_faint } else { th.ring(i, 7, 0) };
            if ch.is_dir {
                icons::folder(ui.painter(), ir, col);
            } else {
                ui.painter().circle_filled(ir.center(), 5.0, col);
            }
            let name = if ch.aggregate && !is_deeper(ch) { format!("{} smaller files", group(ch.files)) } else { ch.name.clone() };
            ui.painter().text(pos2(r.left() + 32.0, r.top() + 12.0), Align2::LEFT_CENTER, truncate(&name, 50), FontId::proportional(13.0), if ch.unseen { th.text_weak } else { th.text });
            let bw = (r.width() - 150.0).max(40.0);
            let br = Rect::from_min_size(pos2(r.left() + 32.0, r.top() + 24.0), vec2(bw, 4.0));
            ui.painter().rect_filled(br, CornerRadius::same(2), th.line);
            ui.painter().rect_filled(Rect::from_min_size(br.min, vec2(bw * (ch.size as f32 / top as f32), 4.0)), CornerRadius::same(2), col);
            ui.painter().text(pos2(r.right() - 8.0, r.top() + 12.0), Align2::RIGHT_CENTER, human_size(ch.size), FontId::proportional(13.0), th.text_weak);
            ui.painter().text(pos2(r.right() - 8.0, r.top() + 25.0), Align2::RIGHT_CENTER, format!("{:.1}%", ch.size as f64 * 100.0 / total as f64), FontId::proportional(10.5), th.text_faint);
            let full: Vec<String> = path.iter().cloned().chain(std::iter::once(ch.name.clone())).collect();
            let special = ch.unseen || ch.aggregate;
            if resp.clicked() && ch.is_dir && !special {
                events.push(MapEvent::Drill(full.clone()));
            }
            if crate::clickguard::double_clicked(&resp, ("map-list", &full)) && !ch.is_dir && !special {
                events.push(MapEvent::Open(full.clone()));
            }
            if ch.aggregate && resp.clicked() {
                events.push(MapEvent::Smaller(path.to_vec(), is_deeper(ch)));
            }
            if ch.aggregate {
                resp.on_hover_text(if is_deeper(ch) { "Click to open this folder" } else { "Click to list them" });
            } else if ch.unseen {
                resp.on_hover_text("Space the scan couldn't see: Windows system files, other users' folders, or folders it wasn't allowed into.");
            } else if !special {
                resp.context_menu(|ui| {
                    if ui.button("Open").clicked() {
                        events.push(MapEvent::Open(full.clone()));
                        ui.close_menu();
                    }
                    if ui.button("Show in folder").clicked() {
                        events.push(MapEvent::Reveal(full.clone()));
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("Move to Recycle Bin").clicked() {
                        events.push(MapEvent::Recycle(full.clone()));
                        ui.close_menu();
                    }
                });
            }
        }
    });
}

fn month_chart(ui: &mut egui::Ui, th: &Theme, keys: &[String], rows: &[HashMap<String, u64>]) {
    let h = 180.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h + 22.0), Sense::hover());
    let chart = Rect::from_min_size(rect.min, vec2(rect.width(), h));
    let max = rows.iter().map(|r| r.values().sum::<u64>()).max().unwrap_or(0).max(1);
    let n = keys.len().max(1);
    let bw = chart.width() / n as f32;
    let p = ui.painter();
    for f in [0.5, 1.0] {
        let y = chart.bottom() - chart.height() * f;
        p.hline(chart.x_range(), y, Stroke::new(1.0_f32, th.line.gamma_multiply(0.6)));
        p.text(pos2(chart.left() + 2.0, y - 7.0), Align2::LEFT_CENTER, human_size((max as f32 * f) as u64), FontId::proportional(10.0), th.text_faint);
    }
    let mut hover = None;
    for (i, row) in rows.iter().enumerate() {
        let x = chart.left() + i as f32 * bw;
        let mut y = chart.bottom();
        let mut cats: Vec<(&String, &u64)> = row.iter().collect();
        cats.sort_by_key(|c| std::cmp::Reverse(*c.1));
        for (c, b) in &cats {
            let hh = chart.height() * (**b as f32 / max as f32);
            let r = Rect::from_min_max(pos2(x + bw * 0.15, y - hh), pos2(x + bw * 0.85, y));
            p.rect_filled(r, CornerRadius::same(2), category_color(c, th.dark));
            y -= hh;
        }
        let col = Rect::from_min_max(pos2(x, chart.top()), pos2(x + bw, chart.bottom()));
        if resp.hovered() && ui.ctx().pointer_latest_pos().is_some_and(|q| col.contains(q)) {
            let total: u64 = row.values().sum();
            let mut text = format!("{}: {}", month_label(&keys[i], true), human_size(total));
            for (c, b) in cats.iter().take(5) {
                text.push_str(&format!("\n{}  {}", cat_label(c), human_size(**b)));
            }
            hover = Some(text);
        }
        if i % 3 == 0 || i + 1 == n {
            p.text(pos2(x + bw / 2.0, chart.bottom() + 11.0), Align2::CENTER_CENTER, month_label(&keys[i], false), FontId::proportional(10.0), th.text_faint);
        }
    }
    if let Some(t) = hover {
        resp.on_hover_text_at_pointer(t);
    }
}

fn line_chart(ui: &mut egui::Ui, th: &Theme, series: &[(i64, u64, u64)]) {
    let h = 140.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h + 18.0), Sense::hover());
    let chart = Rect::from_min_size(rect.min + vec2(0.0, 4.0), vec2(rect.width(), h - 4.0));
    let (t0, t1) = (series[0].0, series.last().unwrap().0.max(series[0].0 + 1));
    let lo = series.iter().map(|s| s.1).min().unwrap_or(0);
    let hi = series.iter().map(|s| s.1).max().unwrap_or(1);
    let pad = ((hi - lo) / 5).max(1024 * 1024 * 1024);
    let (lo, hi) = (lo.saturating_sub(pad), hi + pad);
    let pt = |s: &(i64, u64, u64)| pos2(chart.left() + chart.width() * ((s.0 - t0) as f32 / (t1 - t0) as f32), chart.bottom() - chart.height() * ((s.1 - lo) as f32 / (hi - lo) as f32));
    let pts: Vec<Pos2> = series.iter().map(pt).collect();
    let p = ui.painter();
    // Area under the line.
    let mut m = Mesh::default();
    let fill = th.accent.gamma_multiply(0.18);
    for w in pts.windows(2) {
        let b = m.vertices.len() as u32;
        m.colored_vertex(w[0], fill);
        m.colored_vertex(pos2(w[0].x, chart.bottom()), fill);
        m.colored_vertex(w[1], fill);
        m.colored_vertex(pos2(w[1].x, chart.bottom()), fill);
        m.add_triangle(b, b + 1, b + 2);
        m.add_triangle(b + 1, b + 3, b + 2);
    }
    p.add(m);
    p.add(egui::Shape::line(pts.clone(), Stroke::new(2.0_f32, th.accent)));
    p.text(pos2(chart.left() + 2.0, chart.top() + 6.0), Align2::LEFT_CENTER, human_size(hi), FontId::proportional(10.0), th.text_faint);
    p.text(pos2(chart.left() + 2.0, chart.bottom() - 6.0), Align2::LEFT_CENTER, human_size(lo), FontId::proportional(10.0), th.text_faint);
    p.text(pos2(chart.left(), rect.bottom() - 6.0), Align2::LEFT_CENTER, ago(t0), FontId::proportional(10.0), th.text_faint);
    p.text(pos2(chart.right(), rect.bottom() - 6.0), Align2::RIGHT_CENTER, "now", FontId::proportional(10.0), th.text_faint);
    if let Some(q) = ui.ctx().pointer_latest_pos().filter(|q| resp.hovered() && chart.contains(*q)) {
        if let Some((i, _)) = pts.iter().enumerate().min_by(|a, b| (a.1.x - q.x).abs().total_cmp(&(b.1.x - q.x).abs())) {
            p.circle_filled(pts[i], 4.0, th.accent);
            let s = series[i];
            resp.on_hover_text_at_pointer(format!("{}: {} used of {}", ago(s.0), human_size(s.1), human_size(s.2)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emptying_the_bin_that_crashed_can_be_asked_again() {
        let mut s = SpaceState::default();
        let (tx, rx) = channel();
        s.emptying = Some(rx);
        assert!(s.bin_answer().is_none() && s.emptying.is_some(), "still at it");
        drop(tx);
        assert!(s.bin_answer().is_some_and(|r| r.is_err()));
        assert!(s.emptying.is_none());
    }

    #[test]
    fn month_labels() {
        assert_eq!(month_label("2025-03", false), "Mar 25");
        assert_eq!(month_label("2025-12", true), "December 2025");
        assert_eq!(month_label("bad", false), "Jan ad");
    }

    #[test]
    fn grouping() {
        assert_eq!(group(1_000), "1,000");
        assert_eq!(group(999), "999");
    }

    #[test]
    fn annulus_builds_triangles() {
        let mut m = Mesh::default();
        annulus(&mut m, pos2(0.0, 0.0), 10.0, 20.0, 0.0, PI, Color32::RED);
        assert!(m.indices.len() >= 6);
        assert_eq!(m.indices.len() % 3, 0);
        assert!(m.vertices.len() >= 4);
    }

    #[test]
    fn smaller_files_are_the_ones_without_a_name_on_the_map() {
        let d = std::env::temp_dir().join(format!("trees-smaller-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        // One more than the map names, so the two smallest are lumped.
        // Whole blocks apart: on Linux the scan counts the space used on disk.
        for i in 0..49usize {
            std::fs::write(d.join(format!("f{i:02}.bin")), vec![1u8; (50 - i) * 4096]).unwrap();
        }
        let r = scan::run(&scan::test_job(d.clone())).unwrap();
        let lump = r.tree.children.iter().find(|c| c.aggregate).expect("lumped");
        assert!(!is_deeper(lump));
        let named: HashSet<String> = r.tree.children.iter().filter(|c| !c.is_dir && !c.aggregate).map(|c| c.name.clone()).collect();
        let got = smaller_files(&d, &named);
        assert_eq!(got.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["f47.bin", "f48.bin"]);
        assert_eq!((got.len() as u64, got.iter().map(|e| e.size).sum::<u64>()), (lump.files, lump.size));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn opening_a_folder_drops_the_scan_of_the_one_before() {
        let ctx = egui::Context::default();
        let mut s = SpaceState::default();
        let old = Arc::new(scan::test_job(PathBuf::from("/old")));
        s.target = Some("/old".into());
        s.job = Some(old.clone());
        s.switch_to(PathBuf::from("/trees-no-such-folder"), &ctx);
        assert!(old.cancel.load(Ordering::Relaxed) && s.job.is_none() && s.loading.is_some());
        s.cancel();
        assert!(s.loading.is_none());
    }

    /// Nothing counts as cleared because it was clicked: only what went.
    #[test]
    fn what_windows_refused_is_not_counted_as_cleared() {
        let d = std::env::temp_dir().join(format!("trees-refused-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        for (n, size) in [("held.bin", 900), ("b.bin", 20)] {
            std::fs::write(d.join(n), vec![0; size]).unwrap();
        }
        let file = |n: &str, size| Node { name: n.into(), size, files: 1, ..Default::default() };
        let tree = Node { name: "r".into(), is_dir: true, size: 920, files: 2, children: vec![file("held.bin", 900), file("b.bin", 20)], ..Default::default() };
        let mut s = SpaceState { result: Some(Arc::new(ScanResult { root: d.clone(), tree, analysis: Default::default(), started: 0, seconds: 0.0, volume: None, full: 0, read: 0, reused: 0, unsure: 0, names_unasked: false, index: Default::default() })), ..Default::default() };
        let j = crate::fileops::start(crate::fileops::OpKind::Recycle, vec![d.join("held.bin"), d.join("b.bin")], None);
        while !j.finished.load(Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(s.job_done(&j, &mut Default::default()));
        assert_eq!((s.binned, s.freed, s.result.as_ref().unwrap().tree.size), (20, 0, 900));
        assert!(!s.gone.contains(&d.join("held.bin")));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// What went from inside a cache that's in use is in the job's list of
    /// finished files and in its report on that cache: it counts once.
    #[test]
    fn a_part_emptied_cache_counts_once() {
        let d = std::env::temp_dir().join(format!("trees-partly-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let dir = d.join("AppData/Local/Maker/DXCache");
        std::fs::create_dir_all(&dir).unwrap();
        let names = ["a", "b", "c", "e", "held1", "held2"];
        for n in names {
            std::fs::write(dir.join(n), [0u8; 20]).unwrap();
        }
        let files = names.iter().map(|n| Node { name: n.to_string(), size: 20, files: 1, ..Default::default() }).collect();
        let tree = ["DXCache", "Maker", "Local", "AppData", "r"].iter().fold(files, |children: Vec<Node>, n| vec![Node { name: n.to_string(), is_dir: true, size: 120, files: 6, children, ..Default::default() }]).remove(0);
        let mut s = SpaceState { result: Some(Arc::new(ScanResult { root: d.clone(), tree, analysis: Default::default(), started: 0, seconds: 0.0, volume: None, full: 0, read: 0, reused: 0, unsure: 0, names_unasked: false, index: Default::default() })), ..Default::default() };
        s.tips = vec![Tip { id: "cache", title: String::new(), bytes: 120, estimate: false, detail: String::new(), how: String::new(), items: vec![(dir.clone(), 120, String::new())], bulk_ok: false }];
        let j = crate::fileops::start(crate::fileops::OpKind::Recycle, vec![dir.clone()], None);
        while !j.finished.load(Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let e = j.emptied.lock().unwrap().clone();
        assert_eq!(e, [crate::fileops::Emptied { folder: dir.clone(), went: 80, stayed: 40, files_stayed: 2 }]);
        assert!(s.job_done(&j, &mut Default::default()));
        assert_eq!((s.binned, s.freed), (80, 0));
        assert_eq!(s.partly[&dir], 80);
        let t = s.live_tips();
        assert_eq!((t.len(), t[0].bytes, t[0].items[0].1), (1, 40, 40));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn removing_a_recycled_folder_updates_the_tree() {
        let mut s = SpaceState::default();
        let mut root = Node { name: "r".into(), is_dir: true, size: 30, files: 3, ..Default::default() };
        let a = Node { name: "a".into(), is_dir: true, size: 20, files: 2, ..Default::default() };
        let b = Node { name: "b".into(), size: 10, files: 1, ..Default::default() };
        root.children = vec![a, b];
        s.result = Some(Arc::new(ScanResult { root: PathBuf::from("/x"), tree: root, analysis: Default::default(), started: 0, seconds: 0.0, volume: None, full: 0, read: 0, reused: 0, unsure: 0, names_unasked: false, index: Default::default() }));
        s.path = vec!["a".into()];
        s.removed(Path::new("/x/a"), true);
        let r = s.result.as_ref().unwrap();
        assert_eq!(r.tree.size, 10);
        assert_eq!(r.tree.children.len(), 1);
        assert!(s.path.is_empty());
        assert_eq!((s.binned, s.freed), (20, 0), "in the Recycle Bin it still takes space");
        s.removed(Path::new("/x/b"), false);
        assert_eq!((s.binned, s.freed), (20, 10));
        s.emptied(&crate::fileops::Emptied { folder: "/x/c".into(), went: 5, ..Default::default() });
        s.emptied(&crate::fileops::Emptied { folder: "/other/c".into(), went: 7, ..Default::default() });
        assert_eq!((s.binned, s.partly[Path::new("/x/c")]), (25, 5));
        let item = |p: &str, b| (PathBuf::from(p), b, String::new());
        s.tips = vec![Tip { id: "cache", title: String::new(), bytes: 60, estimate: false, detail: String::new(), how: String::new(), items: vec![item("/x/a", 20), item("/x/c", 40)], bulk_ok: false }];
        let t = s.live_tips();
        assert_eq!((t[0].bytes, t[0].items.len(), t[0].items[0].1), (35, 1, 35), "only what's left to clear");
        s.bin_emptied();
        assert_eq!((s.binned, s.freed), (0, 35));
        assert!(s.gone.contains(Path::new("/x/a")));
    }
}
