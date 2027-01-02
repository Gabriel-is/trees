//! View → Right-click menu…: show, hide and reorder the items of trees' own
//! right-click menu, pin commands from the Windows menu into it, or make the
//! Windows menu the right-click menu again (BUGS-wed #6). The model and its
//! rules are in ctxmenu.rs.

use super::*;
use crate::ctxmenu::Key;

impl App {
    pub(super) fn menu_prefs_window(&mut self, ctx: &egui::Context) {
        if !self.menu_prefs_open {
            return;
        }
        let th = self.theme;
        let mut open = true;
        let mut changed = false;
        let max_h = (ctx.screen_rect().height() - 80.0).max(200.0);
        egui::Window::new("Right-click menu").open(&mut open).collapsible(false).resizable(false).default_width(420.0).max_height(max_h).show(ctx, |ui| {
            egui::ScrollArea::vertical().max_height(max_h - 40.0).show(ui, |ui| {
                let m = &mut self.settings.menu;
                if crate::theme::tick_box(ui, &mut m.native_first, "Right-click opens the Windows menu").on_hover_text("With trees' items on top of it, as in trees 0.4.0").changed() {
                    changed = true;
                }
                ui.label(RichText::new("Alt+right-click always opens the Windows menu; \"More options\" in trees' menu does too.").color(th.text_weak).small());
                ui.add_space(8.0);
                ui.label(RichText::new("Items, in order").strong());
                ui.label(RichText::new("Untick to hide. Items only show where they apply (Tree map on one folder...).").color(th.text_weak).small());
                ui.add_space(4.0);
                let keys = m.ordered();
                let mut mv: Option<(usize, usize)> = None;
                let mut unpin: Option<String> = None;
                egui::Grid::new("menu-items").num_columns(3).spacing(vec2(8.0, 2.0)).show(ui, |ui| {
                    for (i, k) in keys.iter().enumerate() {
                        let (label, can_hide) = match k {
                            Key::Item(it) => (it.label().to_string(), it.can_hide()),
                            Key::Verb(v) => {
                                let pv = &m.verbs[*v];
                                (format!("{}  (Windows)", if pv.label.is_empty() { &pv.verb } else { &pv.label }), true)
                            }
                        };
                        let mut shown = !m.is_hidden(k);
                        let cb = ui.add_enabled(can_hide, egui::Checkbox::new(&mut shown, label));
                        let cb = if can_hide { cb } else { cb.on_disabled_hover_text("Always there: it's the way to everything Windows and other apps add") };
                        if cb.changed() {
                            m.set_hidden(k, !shown);
                            changed = true;
                        }
                        ui.horizontal(|ui| {
                            if ui.add_enabled(i > 0, egui::Button::new("↑").small()).on_hover_text("Move up").clicked() {
                                mv = Some((i, i - 1));
                            }
                            if ui.add_enabled(i + 1 < keys.len(), egui::Button::new("↓").small()).on_hover_text("Move down").clicked() {
                                mv = Some((i, i + 1));
                            }
                        });
                        if let Key::Verb(v) = k {
                            if ui.small_button("Unpin").clicked() {
                                unpin = Some(m.verbs[*v].verb.clone());
                            }
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                    }
                });
                if let Some((a, b)) = mv {
                    m.move_key(a, b);
                    changed = true;
                }
                if let Some(v) = unpin {
                    m.unpin_verb(&v);
                    changed = true;
                }
                if ui.button("Back to the default order").clicked() {
                    m.reset();
                    changed = true;
                }
                ui.add_space(10.0);
                ui.label(RichText::new("Pin from the Windows menu").strong());
                let seen: Vec<(String, String)> = shell::seen_verbs().into_iter().filter(|(v, _)| !m.is_pinned(v)).collect();
                if seen.is_empty() {
                    ui.label(
                        RichText::new("Open the Windows menu once (right-click → More options) and its commands show up here to pin. Some apps' commands can't be pinned (they have no name Windows can call them by).")
                            .color(th.text_weak)
                            .small(),
                    );
                } else {
                    for (verb, label) in seen {
                        ui.horizontal(|ui| {
                            if ui.small_button("Pin").clicked() {
                                m.pin_verb(&verb, &label);
                                changed = true;
                            }
                            ui.label(label).on_hover_text(&verb);
                        });
                    }
                }
            });
        });
        self.menu_prefs_open = open;
        if changed {
            self.save_soon();
        }
    }
}
