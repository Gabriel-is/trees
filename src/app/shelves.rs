//! Shelves in the window: the sidebar's list, the bar over an open one, and
//! putting things on and off (the model is shelf.rs).

use super::*;
use crate::shelf::{self, Shelf};

impl App {
    fn shelf_index(&self, id: u64) -> Option<usize> {
        self.settings.shelves.iter().position(|s| s.id == id)
    }

    /// Save a changed shelf and show it as it is now in every tab.
    fn shelf_changed(&mut self, id: u64, ctx: &egui::Context) {
        let now = self.shelf_index(id).map(|i| self.settings.shelves[i].clone());
        for t in &mut self.tabs {
            if t.shelf_changed(id, now.as_ref()) {
                t.reload(ctx);
            }
        }
        self.save_soon();
    }

    /// A label came or went: shelves that go by one read again.
    pub(super) fn labels_changed(&mut self, ctx: &egui::Context) {
        for t in &mut self.tabs {
            if t.search.is_none() && t.loc.shelf().is_some_and(|s| s.tag.is_some()) {
                t.reload(ctx);
            }
        }
    }

    pub(super) fn shelf_tag_renamed(&mut self, from: &str, to: &str, ctx: &egui::Context) {
        let ids: Vec<u64> = self.settings.shelves.iter_mut().filter(|s| s.tag.as_deref() == Some(from)).map(|s| { s.tag = Some(to.to_string()); s.id }).collect();
        for id in ids {
            self.shelf_changed(id, ctx);
        }
    }

    pub(super) fn no_target(&mut self) {
        if let Some(s) = self.tab_ref().loc.shelf() {
            let m = format!("{} has no folder to save in. Put a folder on it first.", s.name);
            self.toast(m);
        }
    }

    pub(super) fn shelf_named(&self, name: &str) -> Option<&Shelf> {
        let name = name.trim().to_lowercase();
        self.settings.shelves.iter().find(|s| s.name.to_lowercase() == name)
    }

    pub(super) fn new_shelf(&mut self, name: &str) -> u64 {
        let v = &mut self.settings.shelves;
        v.push(Shelf { name: shelf::free_name(v, name), ..Default::default() });
        shelf::number(v);
        self.save_soon();
        self.settings.shelves.last().map_or(0, |s| s.id)
    }

    /// Made by hand: open it, with its name ready to type.
    fn start_shelf(&mut self, paths: &[PathBuf], ctx: &egui::Context) {
        let id = self.new_shelf("Shelf");
        if let Err(e) = self.put_on_shelf(id, paths, ctx) {
            self.toast(e);
        }
        self.shelf_edit = self.shelf_index(id).map(|i| (id, self.settings.shelves[i].name.clone()));
        self.open_shelf(id, true, ctx);
    }

    pub(super) fn put_on_shelf_asked(&mut self, id: Option<u64>, paths: &[PathBuf], ctx: &egui::Context) {
        let Some(id) = id else { return self.start_shelf(paths, ctx) };
        let text = match self.put_on_shelf(id, paths, ctx) {
            Ok(0) => "Already there".to_string(),
            Ok(n) => format!("Put {n} item{} on {}", if n == 1 { "" } else { "s" }, self.shelf_index(id).map_or("", |i| &self.settings.shelves[i].name)),
            Err(e) => e,
        };
        self.toast(text);
    }

    /// How many were put on.
    pub(super) fn put_on_shelf(&mut self, id: u64, paths: &[PathBuf], ctx: &egui::Context) -> Result<usize, String> {
        let Some(i) = self.shelf_index(id) else { return Ok(0) };
        let (dirs, files): (Vec<PathBuf>, Vec<PathBuf>) = paths.iter().cloned().partition(|p| p.is_dir());
        let mut n = files.len();
        if !files.is_empty() {
            let tag = self.settings.shelves[i].tag.clone().unwrap_or_else(|| {
                // Not one that is there already, for something else or from
                // another shelf that once had this name.
                let mut used: Vec<Shelf> = self.settings.shelves.iter().filter_map(|s| s.tag.clone()).map(|name| Shelf { name, ..Default::default() }).collect();
                used.extend(self.labels.tags.iter().map(|t| Shelf { name: t.0.name.clone(), ..Default::default() }));
                shelf::free_name(&used, &self.settings.shelves[i].name)
            });
            self.labels.tag_named(files, tag.clone(), true)?;
            self.settings.shelves[i].tag = Some(tag);
        }
        for d in &dirs {
            n += usize::from(self.settings.shelves[i].add(d));
        }
        self.shelf_changed(id, ctx);
        Ok(n)
    }

    pub(super) fn take_off_shelf_asked(&mut self, id: u64, paths: Vec<PathBuf>, ctx: &egui::Context) {
        let text = match self.take_off_shelf(id, paths, ctx) {
            Ok((off, 0)) => format!("Took {off} item{} off the shelf. Nothing was deleted.", if off == 1 { "" } else { "s" }),
            Ok((off, kept)) => format!("Took {off} off the shelf. {kept} stay, because their folder is on it."),
            Err(e) => e,
        };
        self.toast(text);
    }

    /// (taken off, still there because their folder is on the shelf).
    pub(super) fn take_off_shelf(&mut self, id: u64, paths: Vec<PathBuf>, ctx: &egui::Context) -> Result<(usize, usize), String> {
        let Some(i) = self.shelf_index(id) else { return Ok((0, 0)) };
        let s = self.settings.shelves[i].clone();
        let (folders, rest): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| s.holds(p));
        let (inside, by_hand): (Vec<PathBuf>, Vec<PathBuf>) = rest.into_iter().partition(|p| p.parent().is_some_and(|d| s.holds(d)));
        let mut off = folders.len();
        if let (false, Some(tag)) = (by_hand.is_empty(), &s.tag) {
            off += by_hand.len();
            self.labels.tag_named(by_hand, tag.clone(), false)?;
        }
        if !folders.is_empty() {
            folders.iter().for_each(|f| self.settings.shelves[i].remove(f));
            self.shelf_changed(id, ctx);
        }
        Ok((off, inside.len()))
    }

    pub(super) fn open_shelf(&mut self, id: u64, new_tab: bool, ctx: &egui::Context) {
        let Some(s) = self.shelf_index(id).map(|i| self.settings.shelves[i].clone()) else { return };
        if new_tab {
            let mut t = Tab::new(Location::Shelf(s)).sorted_by(self.settings.sort);
            t.reload(ctx);
            self.tabs.push(t);
            self.active = self.tabs.len() - 1;
        } else {
            self.tab().view = TabView::Files;
            self.tab().go(Location::Shelf(s), ctx);
        }
    }

    pub(super) fn shelves_section(&mut self, ui: &mut egui::Ui, th: &Theme) {
        let ctx = ui.ctx().clone();
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            section(ui, th, "Shelves");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icons::button(ui, Icon::Plus, 20.0, false, true, "New shelf: folders and files from anywhere in one view").clicked() {
                    self.start_shelf(&[], &ctx);
                }
            });
        });
        if self.settings.shelves.is_empty() {
            ui.label(RichText::new("Several folders and files in one view. Right-click them → Put on shelf.").color(th.text_faint).small());
            return;
        }
        let here = self.current_dir();
        let open_now = self.tab_ref().loc.shelf().map(|s| s.id);
        let (mut changed, mut remove) = (None, None);
        for (i, s) in self.settings.shelves.clone().into_iter().enumerate() {
            if let Some((_, text)) = self.shelf_edit.as_mut().filter(|(id, _)| *id == s.id) {
                let r = ui.add(egui::TextEdit::singleline(text).desired_width(f32::INFINITY));
                if !r.has_focus() && !r.lost_focus() {
                    r.request_focus();
                }
                if r.lost_focus() {
                    let name = text.trim().to_string();
                    let keep = ui.input(|i| i.key_pressed(egui::Key::Escape));
                    self.shelf_edit = None;
                    if !name.is_empty() && !keep && name != s.name {
                        let others: Vec<Shelf> = self.settings.shelves.iter().filter(|x| x.id != s.id).cloned().collect();
                        let name = shelf::free_name(&others, &name);
                        if let Some(t) = &s.tag {
                            // Done once the store says so; until then it's under the old name.
                            self.labels.rename_tag(t.clone(), name.clone());
                        }
                        self.settings.shelves[i].name = name;
                        changed = Some(s.id);
                    }
                }
                continue;
            }
            let list = s.folders.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n");
            let r = side_item(ui, th, Icon::Grid, &s.name, open_now == Some(s.id), None).on_hover_text(if list.is_empty() { "No folders on it yet".to_string() } else { list });
            if r.clicked() {
                let new_tab = ui.input(|i| i.modifiers.command);
                self.open_shelf(s.id, new_tab, &ctx);
            }
            if r.middle_clicked() {
                self.open_shelf(s.id, true, &ctx);
            }
            if let Some(p) = r.dnd_release_payload::<crate::browser::DragFiles>() {
                self.actions.push(Action::PutOnShelf { shelf: Some(s.id), paths: p.0.clone() });
            }
            r.context_menu(|ui| {
                if ui.button("Open in new tab").clicked() {
                    self.open_shelf(s.id, true, &ctx);
                    ui.close_menu();
                }
                if let Some(h) = here.as_ref().filter(|h| !s.holds(h)) {
                    if ui.button("Put this folder on it").clicked() {
                        self.actions.push(Action::PutOnShelf { shelf: Some(s.id), paths: vec![h.clone()] });
                        ui.close_menu();
                    }
                }
                if !s.folders.is_empty() {
                    ui.menu_button("Save new files to", |ui| {
                        for p in &s.folders {
                            if ui.selectable_label(s.target() == Some(p), p.display().to_string()).clicked() {
                                self.settings.shelves[i].save_to = Some(p.clone());
                                changed = Some(s.id);
                                ui.close_menu();
                            }
                        }
                    });
                    ui.menu_button("Take a folder off", |ui| {
                        for p in &s.folders {
                            if ui.button(p.display().to_string()).clicked() {
                                self.settings.shelves[i].remove(p);
                                changed = Some(s.id);
                                ui.close_menu();
                            }
                        }
                    });
                }
                if ui.button("Rename").clicked() {
                    self.shelf_edit = Some((s.id, s.name.clone()));
                    ui.close_menu();
                }
                if ui.button("Remove shelf").on_hover_text("Its files and folders stay where they are").clicked() {
                    remove = Some(s.id);
                    ui.close_menu();
                }
            });
        }
        if let Some(id) = remove {
            self.settings.shelves.retain(|s| s.id != id);
            changed = Some(id);
        }
        if let Some(id) = changed {
            self.shelf_changed(id, &ctx);
        }
    }

    /// The folder an item on the open shelf is in.
    pub(crate) fn shelf_source(&self, p: &Path) -> Option<String> {
        let t = self.tab_ref();
        if t.lib_folder.is_some() {
            return None; // narrowed to one already
        }
        t.loc.shelf()?;
        Some(p.parent()?.file_name()?.to_string_lossy().into_owned())
    }

    /// Over an open shelf: its folders (click one to see only that), where new
    /// files go, and what couldn't be read.
    pub(crate) fn shelf_bar(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        let t = self.tab_ref();
        let Some(s) = t.loc.shelf().cloned() else { return };
        let (under, notes) = (t.lib_folder.clone(), t.notes.clone());
        let mut pick: Option<Option<PathBuf>> = None;
        egui::ScrollArea::horizontal().id_salt("shelf-folders").max_height(36.0).show(ui, |ui| {
            ui.horizontal(|ui| {
                let chip = |ui: &mut egui::Ui, on: bool, text: &str, tip: String| -> bool {
                    let b = egui::Button::new(RichText::new(text).color(if on { Color32::WHITE } else { th.text }).size(12.5)).fill(if on { th.accent } else { th.card }).corner_radius(12.0);
                    ui.add(b).on_hover_text(tip).clicked()
                };
                if chip(ui, under.is_none(), "All of it", "Everything on the shelf".into()) {
                    pick = Some(None);
                }
                for f in &s.folders {
                    let name = f.file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or_else(|| f.display().to_string());
                    let on = under.as_ref() == Some(f);
                    if chip(ui, on, &truncate(&name, 22), f.display().to_string()) {
                        pick = Some(if on { None } else { Some(f.clone()) });
                    }
                }
                if let Some(d) = s.target() {
                    let name = d.file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or_else(|| d.display().to_string());
                    ui.label(RichText::new(format!("New files go to {}", truncate(&name, 24))).color(th.text_faint).small()).on_hover_text(format!("{}\nChange it: right-click the shelf → Save new files to", d.display()));
                }
            });
        });
        for n in notes.iter().take(3) {
            ui.label(RichText::new(n).color(th.warn).small());
        }
        if notes.len() > 3 {
            ui.label(RichText::new(format!("and {} more", notes.len() - 3)).color(th.warn).small()).on_hover_text(notes[3..].join("\n"));
        }
        ui.add_space(4.0);
        if let Some(p) = pick {
            let hidden = self.settings.show_hidden;
            self.tab().lib_folder = p;
            self.tab().refilter(hidden);
        }
    }
}
