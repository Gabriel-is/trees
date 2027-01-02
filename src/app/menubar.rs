//! The menu bar along the top, scrub-style: File, Edit, View, Go, Tools,
//! Help, each item with its shortcut. Plus the two windows Help opens:
//! keyboard shortcuts, and credits & licenses.

use super::*;

const REPO: &str = "https://github.com/Gabriel-is/trees";

/// Every shortcut, grouped, for the Help window (and kept next to the
/// menu so the two don't drift).
pub const SHORTCUTS: &[(&str, &[(&str, &str)])] = &[
    ("Tabs and moving around", &[
        ("Ctrl+T", "New tab"),
        ("Ctrl+W", "Close tab"),
        ("Ctrl+Tab / Ctrl+Shift+Tab", "Next / previous tab"),
        ("Alt+Left, Backspace, mouse back", "Back"),
        ("Alt+Right, mouse forward", "Forward"),
        ("Alt+Up", "Up one folder"),
        ("Ctrl+L, Alt+D, F4", "Type a path"),
        ("Ctrl+F, Ctrl+E, F3", "Search"),
        ("F5", "Refresh"),
    ]),
    ("Files", &[
        ("Enter", "Open"),
        ("Alt+Enter", "Properties"),
        ("F2", "Rename"),
        ("Delete", "Recycle Bin"),
        ("Shift+Delete", "Delete for good"),
        ("Ctrl+C / Ctrl+X / Ctrl+V", "Copy / cut / paste"),
        ("Ctrl+Shift+C", "Copy path"),
        ("Ctrl+Z", "Undo"),
        ("Ctrl+Shift+N", "New folder"),
        ("Ctrl+A", "Select all"),
        ("Arrows, Home, End, PgUp, PgDn", "Move (Shift: select)"),
        ("Letters", "Jump to a name"),
        ("Esc", "Clear search or selection"),
        ("Right-click", "trees' menu (View → Right-click menu… sets it up)"),
        ("Alt+right-click", "The Windows menu, with every app's extras"),
        ("Shift+right-click", "Info card (on empty space: the Windows folder menu)"),
    ]),
    ("Previews", &[
        ("Space", "Play / pause the preview pane"),
        ("M", "Sound on / off for hover previews"),
    ]),
    ("Folders", &[
        ("Shift+wheel / Shift+click on a folder", "Flip through its faces"),
        ("Ctrl+I", "Folder insights on / off"),
    ]),
    ("Help", &[
        ("Ctrl+/", "This list"),
        ("F1", "Feedback checklist"),
    ]),
];

#[derive(Default)]
pub struct HelpWindows {
    pub keys: bool,
    pub credits: bool,
}

impl App {
    pub(super) fn menu_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let th = self.theme;
        let dir = self.current_dir();
        let into = self.target_dir().is_some();
        let has_sel = !self.tab_ref().selected.is_empty();
        let (can_back, can_fwd) = (self.tab_ref().can_go_back(), !self.tab_ref().forward.is_empty());
        let can_up = self.tab_ref().loc != Location::Computer;
        let has_clip = self.clip.is_some() || crate::shell::clipboard_has_files();
        egui::menu::bar(ui, |ui| {
            ui.style_mut().visuals.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
            ui.style_mut().spacing.menu_width = 280.0;
            let item = |ui: &mut egui::Ui, on: bool, label: &str, key: &str| -> bool {
                let b = ui.add_enabled(on, egui::Button::new(label).shortcut_text(key)).clicked();
                if b {
                    ui.close_menu();
                }
                b
            };
            ui.menu_button("File", |ui| {
                if item(ui, true, "New tab", "Ctrl+T") {
                    let loc = self.tab_ref().loc.clone();
                    let mut t = Tab::new(loc).sorted_by(self.settings.sort);
                    t.reload(ctx);
                    self.tabs.push(t);
                    self.active = self.tabs.len() - 1;
                }
                if item(ui, into, "New folder", "Ctrl+Shift+N") {
                    self.actions.push(Action::NewFolder);
                }
                if item(ui, into, "New text document", "") {
                    self.actions.push(Action::NewTextFile);
                }
                ui.separator();
                if item(ui, has_sel, "Open", "Enter") {
                    for p in self.tab_ref().selected_paths() {
                        self.actions.push(Action::Open(p));
                    }
                }
                if item(ui, has_sel, "Properties", "Alt+Enter") {
                    let p = self.tab_ref().selected_paths();
                    self.actions.push(Action::Properties(p));
                }
                if let Some(d) = &dir {
                    if item(ui, true, "Open terminal here", "") {
                        self.actions.push(Action::Terminal(d.clone()));
                    }
                    if item(ui, true, "Open in the system file manager", "") {
                        let _ = shell::open(d);
                    }
                }
                ui.separator();
                if item(ui, true, "Close tab", "Ctrl+W") {
                    self.close_tab(self.active);
                }
                if item(ui, true, "Quit", "Alt+F4") {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("Edit", |ui| {
                let undo = self.undo.last().map(|u| u.1.label()).unwrap_or_else(|| "Undo".into());
                if item(ui, self.undo.last().is_some(), &undo, "Ctrl+Z") {
                    self.actions.push(Action::Undo);
                }
                ui.separator();
                if item(ui, has_sel, "Cut", "Ctrl+X") {
                    self.actions.push(Action::Cut);
                }
                if item(ui, has_sel, "Copy", "Ctrl+C") {
                    self.actions.push(Action::Copy);
                }
                if item(ui, has_clip && into, "Paste", "Ctrl+V") {
                    self.actions.push(Action::Paste);
                }
                if item(ui, has_sel, "Copy path", "Ctrl+Shift+C") {
                    let p = self.tab_ref().selected_paths();
                    self.actions.push(Action::CopyPath(p));
                }
                ui.separator();
                if item(ui, has_sel, "Rename", "F2") {
                    if let Some(p) = self.tab_ref().selected_paths().first() {
                        self.actions.push(Action::Rename(p.clone()));
                    }
                }
                if item(ui, has_sel, "Move to the Recycle Bin", "Delete") {
                    let p = self.tab_ref().selected_paths();
                    self.actions.push(Action::Recycle(p));
                }
                if item(ui, has_sel, "Delete for good", "Shift+Delete") {
                    let p = self.tab_ref().selected_paths();
                    self.actions.push(Action::DeleteForever(p));
                }
                ui.separator();
                if item(ui, true, "Select all", "Ctrl+A") {
                    self.actions.push(Action::SelectAll);
                }
                if item(ui, true, "Invert selection", "") {
                    self.tab().invert_selection();
                }
                if item(ui, true, "Search", "Ctrl+F") {
                    self.focus_search = true;
                }
            });
            ui.menu_button("View", |ui| {
                let v = self.settings.view;
                if ui.selectable_label(v == ViewMode::Grid, "Thumbnails").clicked() {
                    self.settings.view = ViewMode::Grid;
                    self.save_soon();
                    ui.close_menu();
                }
                if ui.selectable_label(v == ViewMode::Details, "Details").clicked() {
                    self.settings.view = ViewMode::Details;
                    self.save_soon();
                    ui.close_menu();
                }
                ui.separator();
                let mut pane = self.settings.preview_pane;
                if crate::theme::tick_box(ui, &mut pane, "Preview pane").changed() {
                    self.settings.preview_pane = pane;
                    self.save_soon();
                }
                self.panels_menu(ui);
                let mut ins = self.settings.insights;
                if crate::theme::tick_box(ui, &mut ins, "Folder insights (Ctrl+I)").on_hover_text("With nothing selected, the right pane shows what's in the folder you're in").changed() {
                    self.toggle_insights();
                }
                let mut peek = self.settings.folder_peek;
                if crate::theme::tick_box(ui, &mut peek, "Folder peek on hover").on_hover_text("Rest the mouse on a folder to see its size, types and first few items").changed() {
                    self.settings.folder_peek = peek;
                    self.save_soon();
                }
                if item(ui, true, "Folder faces…", "") {
                    self.fui.decks_open = true;
                }
                if item(ui, true, "Right-click menu…", "") {
                    self.menu_prefs_open = true;
                }
                ui.menu_button("Details columns", |ui| {
                    self.extra_cols_menu(ui);
                });
                let mut hidden = self.settings.show_hidden;
                if crate::theme::tick_box(ui, &mut hidden, "Hidden items").changed() {
                    self.settings.show_hidden = hidden;
                    for t in &mut self.tabs {
                        t.refilter(hidden);
                    }
                    self.save_soon();
                }
                let mut ext = self.settings.show_extensions;
                if crate::theme::tick_box(ui, &mut ext, "File name extensions").changed() {
                    self.settings.show_extensions = ext;
                    self.save_soon();
                }
                let mut ff = self.settings.sort.folders_first;
                if crate::theme::tick_box(ui, &mut ff, "Folders first").changed() {
                    self.settings.sort.folders_first = ff;
                    let (s, h) = (self.settings.sort, self.settings.show_hidden);
                    for t in &mut self.tabs {
                        t.resort(s, h);
                    }
                    self.save_soon();
                }
                ui.menu_button("Sort by", |ui| {
                    use crate::entries::SortKey;
                    for (k, label) in [(SortKey::Name, "Name"), (SortKey::Modified, "Date modified"), (SortKey::Type, "Type"), (SortKey::Size, "Size"), (SortKey::Created, "Date created")] {
                        let on = self.settings.sort.key == k;
                        let txt = if on { format!("{label}  {}", if self.settings.sort.descending { "↓" } else { "↑" }) } else { label.to_string() };
                        if ui.selectable_label(on, txt).clicked() {
                            self.set_sort(k);
                        }
                    }
                });
                ui.separator();
                let mut hp = self.settings.hover_play;
                if crate::theme::tick_box(ui, &mut hp, "Play videos on hover").changed() {
                    self.settings.hover_play = hp;
                    self.save_soon();
                }
                let mut hs = self.settings.hover_sound;
                if crate::theme::tick_box(ui, &mut hs, "Hover previews with sound").changed() {
                    self.settings.hover_sound = hs;
                    self.save_soon();
                }
                ui.separator();
                ui.menu_button("Theme", |ui| {
                    egui::ScrollArea::vertical().max_height(ctx.screen_rect().height() - 120.0).show(ui, |ui| {
                        let egg = crate::eggs::active();
                        for t in Theme::all() {
                            if ui.selectable_label(egg.is_none() && t.name == th.name, t.name).clicked() {
                                self.set_theme(t, ctx);
                                ui.close_menu();
                            }
                        }
                        // Easter egg themes, once their secret has been typed into search.
                        let found: Vec<crate::eggs::Egg> = self.settings.eggs_found.iter().filter_map(|id| crate::eggs::Egg::from_id(id)).collect();
                        if !found.is_empty() {
                            ui.separator();
                            ui.label(RichText::new("Found").color(th.text_faint).small());
                            for e in found {
                                if ui.selectable_label(egg == Some(e), e.label()).clicked() {
                                    self.wear_egg(if egg == Some(e) { None } else { Some(e) }, ctx);
                                    ui.close_menu();
                                }
                            }
                        }
                    });
                });
                if item(ui, true, "Refresh", "F5") {
                    self.tab().reload(ctx);
                    self.refresh_drives();
                }
            });
            ui.menu_button("Go", |ui| {
                if item(ui, can_back, "Back", "Alt+Left") {
                    self.tab().go_back(ctx);
                }
                if item(ui, can_fwd, "Forward", "Alt+Right") {
                    self.tab().go_forward(ctx);
                }
                if item(ui, can_up, "Up", "Alt+Up") {
                    self.tab().go_up(ctx);
                }
                if item(ui, true, "Type a path…", "Ctrl+L") {
                    self.address_edit = self.target_dir().map(|d| d.display().to_string());
                }
                ui.separator();
                if item(ui, true, "This PC", "") {
                    self.actions.push(Action::Navigate(Location::Computer));
                }
                for (label, p) in [("Home", dirs::home_dir()), ("Desktop", dirs::desktop_dir()), ("Downloads", dirs::download_dir()), ("Documents", dirs::document_dir())] {
                    if let Some(p) = p {
                        if item(ui, true, label, "") {
                            self.actions.push(Action::Navigate(Location::Folder(p)));
                        }
                    }
                }
                ui.separator();
                for k in [entries::Kind::Video, entries::Kind::Audio, entries::Kind::Image, entries::Kind::Document] {
                    if item(ui, true, library_title(k), "") {
                        self.actions.push(Action::Library(k));
                    }
                }
                if !self.settings.groups.is_empty() {
                    ui.separator();
                    for g in self.settings.groups.clone() {
                        if item(ui, true, &format!("Open group: {}", g.name), "") {
                            self.open_group(&g, false);
                        }
                    }
                }
            });
            ui.menu_button("Tools", |ui| {
                if item(ui, true, "What's using space here", "") {
                    if let Some(d) = self.target_dir() {
                        self.actions.push(Action::Analyze(d));
                    } else if let Some(d) = self.drives.first() {
                        self.actions.push(Action::Analyze(d.mount.clone()));
                    }
                }
                if let Some(d) = &dir {
                    let pinned = self.settings.pinned.contains(d);
                    if item(ui, true, if pinned { "Unpin this folder" } else { "Pin this folder to the sidebar" }, "") {
                        self.actions.push(if pinned { Action::Unpin(d.clone()) } else { Action::Pin(d.clone()) });
                    }
                }
                ui.separator();
                self.share_menu_items(ui);
                ui.separator();
                if item(ui, true, "Agent access…", "") {
                    self.agent.open = true;
                }
                if item(ui, has_sel, "Ask Claude about the selection", "") {
                    let p = self.tab_ref().selected_paths();
                    self.actions.push(Action::AskClaude(p));
                }
                if item(ui, true, "Connect trees to Claude (MCP)…", "") {
                    ctx_copy_mcp(ui.ctx());
                    self.toast("Copied. Paste it in a terminal: Claude Code then gets trees' search and analyses (read-only).");
                }
                if item(ui, true, "Copy MCP config for other clients", "") {
                    ui.ctx().copy_text(crate::claude::mcp_config_json());
                    self.toast("Copied: paste it into Claude Desktop's or another MCP client's config.");
                }
                ui.separator();
                if item(ui, true, &format!("Check for updates (this is {})", crate::update::current()), "") {
                    crate::update::start_check(self.settings.update_prerelease, self.settings.auto_update || crate::update::can_install(), true, ctx.clone());
                }
                let mut auto = self.settings.auto_update;
                if crate::theme::tick_box(ui, &mut auto, "Install updates automatically").on_hover_text("Downloads new versions in the background and installs them when you close trees").changed() {
                    self.settings.auto_update = auto;
                    self.save_soon();
                }
                let mut pre = self.settings.update_prerelease;
                if crate::theme::tick_box(ui, &mut pre, "Include test versions").on_hover_text("Prereleases: newer, less tried").changed() {
                    self.settings.update_prerelease = pre;
                    self.save_soon();
                }
            });
            ui.menu_button("Help", |ui| {
                if item(ui, true, "Keyboard shortcuts", "Ctrl+/") {
                    self.help.keys = true;
                }
                if item(ui, true, "Feedback checklist", "F1") {
                    self.feedback.load();
                    self.feedback.open = true;
                }
                if item(ui, true, "Report a problem…", "") {
                    let url = format!("{REPO}/issues/new?title=&body={}", crate::feedback::urlencode(&format!("trees {} on {}\n\n", crate::update::current(), std::env::consts::OS)));
                    ctx.open_url(egui::OpenUrl::new_tab(url));
                }
                if item(ui, true, "What's new", "") {
                    ctx.open_url(egui::OpenUrl::new_tab(format!("{REPO}/releases")));
                }
                if item(ui, true, "Credits & licenses", "") {
                    self.help.credits = true;
                }
                if let Some(e) = &self.mpv_error {
                    ui.separator();
                    ui.label(RichText::new("Video previews are off: libmpv wasn't found.").color(th.warn).small());
                    ui.label(RichText::new(truncate(e, 160)).color(th.text_faint).small());
                }
                ui.separator();
                ui.label(RichText::new(format!("trees {}", crate::update::current())).color(th.text_weak));
            });
        });
    }

    pub(super) fn set_theme(&mut self, t: Theme, ctx: &egui::Context) {
        // Picking a normal theme takes an Easter egg theme off.
        crate::eggs::set_active(None);
        self.settings.egg.clear();
        self.settings.theme = t.name.to_string();
        self.settings.dark = t.dark;
        self.theme = t;
        self.theme.apply(ctx);
        self.save_soon();
    }

    pub(super) fn help_windows(&mut self, ctx: &egui::Context) {
        let th = self.theme;
        if self.help.keys {
            let mut open = true;
            egui::Window::new("Keyboard shortcuts").open(&mut open).collapsible(false).default_width(460.0).max_height(ctx.screen_rect().height() - 80.0).show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for (group, keys) in SHORTCUTS {
                        ui.add_space(4.0);
                        ui.label(RichText::new(*group).strong());
                        egui::Grid::new(group).num_columns(2).spacing(vec2(18.0, 4.0)).show(ui, |ui| {
                            for (k, what) in *keys {
                                ui.label(RichText::new(*k).monospace().color(th.text_weak));
                                ui.label(*what);
                                ui.end_row();
                            }
                        });
                    }
                });
            });
            self.help.keys = open;
        }
        if self.help.credits {
            let mut open = true;
            egui::Window::new("Credits & licenses").open(&mut open).collapsible(false).default_width(440.0).show(ctx, |ui| {
                ui.label(format!("trees {}, by Gabriel-is.", crate::update::current()));
                ui.hyperlink(REPO);
                ui.add_space(8.0);
                ui.label("Built with egui/eframe (MIT/Apache-2.0), rayon, image, trash, notify, sysinfo and other Rust crates under MIT/Apache-2.0 licenses.");
                ui.add_space(4.0);
                ui.label("Video and audio previews use libmpv (LGPL-2.1+), loaded at run time from libmpv-2.dll next to trees.exe; its license ships beside it as libmpv-LICENSE.LGPL.txt. Replacing that DLL with your own build works.");
                ui.add_space(4.0);
                ui.label("Themes include scrub's skins.");
            });
            self.help.credits = open;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_list_has_no_blank_or_repeated_keys() {
        let mut seen = std::collections::HashSet::new();
        for (_, keys) in SHORTCUTS {
            for (k, what) in *keys {
                assert!(!k.is_empty() && !what.is_empty());
                assert!(seen.insert(*k), "{k} listed twice");
            }
        }
    }
}
