//! The one search box: searches the folder you're in and everything below
//! it as you type (or every drive: the scope button in the box), with the
//! filter tokens from `query.rs`, and suggests tokens and values while you
//! type them (Tab or click takes one; arrows pick).

use super::*;
use crate::eggs;
use crate::labels;
use crate::query::{self, Query};
use crate::search::Matcher;

/// Search box state for the session.
#[derive(Default)]
pub struct SearchUi {
    /// Search every drive instead of here and below.
    pub everywhere: bool,
    /// The suggestion the arrows picked (None: none picked yet).
    pub pick: Option<usize>,
    /// Where the suggestions showed last frame (kept open while the
    /// mouse is on them, so a click lands).
    pub popup: Option<egui::Rect>,
    /// The Easter egg banner was closed (this session; the theme stays).
    pub egg_note_hidden: bool,
    /// The tab and place `everywhere` was last set for (hunt A B11: the
    /// scope used to stick to every later search in other folders and tabs).
    pub scope_at: Option<(usize, Location)>,
}

impl SearchUi {
    /// The box moved to another tab or place: the scope goes back to "here
    /// and below", or to what that tab's own search used.
    /// `search_everywhere`: the scope of the tab's typed search, if it has one.
    pub fn follow(&mut self, active: usize, loc: &Location, search_everywhere: Option<bool>) {
        if self.scope_at.as_ref().is_some_and(|(a, l)| *a == active && l == loc) {
            return;
        }
        self.everywhere = search_everywhere.unwrap_or(false);
        self.scope_at = Some((active, loc.clone()));
    }
}

const BOX_ID: &str = "search-box";

impl App {
    /// The matcher for what's typed. Tag and person names are matched to the
    /// lists already in memory; their files are found once the search runs.
    fn search_matcher(&self, text: &str) -> Matcher {
        let q = Query::parse(text, crate::folderinfo::now_secs());
        if !q.needs_labels() {
            return Matcher::from_query(q);
        }
        let want = self.label_queries(&q.tags, &q.people, q.fav);
        let unwanted = self.label_queries(&q.not_tags, &q.not_people, q.not_fav);
        // The store and the disk are read on the search's own thread.
        Matcher::from_query(q).with_lookup(Box::new(move |cancel| tags::label_sets(&labels::db_path(), &want, &unwanted, cancel)))
    }

    /// Tag and person names (a prefix will do) as label-store lookups; an
    /// unknown name is id -1, which holds no files.
    fn label_queries(&self, tags: &[String], people: &[String], fav: bool) -> Vec<LabelQuery> {
        let mut want: Vec<LabelQuery> = Vec::new();
        for t in tags {
            let f = labels::fold(t);
            let found = self.labels.tags.iter().find(|(tag, _)| labels::fold(&tag.name) == f).or_else(|| self.labels.tags.iter().find(|(tag, _)| labels::fold(&tag.name).starts_with(&f)));
            want.push(match found {
                Some((tag, _)) => LabelQuery::Tag(tag.id, tag.name.clone()),
                None => LabelQuery::Tag(-1, String::new()),
            });
        }
        for p in people {
            let f = labels::fold(p);
            let found = self.labels.people.iter().find(|(_, n, _)| labels::fold(n) == f).or_else(|| self.labels.people.iter().find(|(_, n, _)| labels::fold(n).starts_with(&f)));
            want.push(match found {
                Some((id, n, _)) => LabelQuery::Person(*id, n.clone()),
                None => LabelQuery::Person(-1, String::new()),
            });
        }
        if fav {
            want.push(LabelQuery::Favorites);
        }
        want
    }

    pub(super) fn start_typed_search(&mut self, ctx: &egui::Context) {
        let roots: Vec<PathBuf> = self.drives.iter().map(|d| d.mount.clone()).collect();
        let q = self.tab_ref().filter.trim().to_string();
        if q.is_empty() {
            return;
        }
        let every_drive = self.sui.everywhere || self.tab_ref().loc == Location::Computer;
        if every_drive && roots.is_empty() && self.drives_rx.is_some() {
            // Just started: the drives aren't listed yet (one folder needs none).
            self.search_due = Some(self.now + 0.1);
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        let m = self.search_matcher(&q);
        let everywhere = self.sui.everywhere;
        self.tab().start_search(q, m, everywhere, ctx, &roots);
    }

    /// The box's text changed (typed, or a suggestion taken).
    fn search_changed(&mut self, ctx: &egui::Context) {
        // A secret word puts on (or takes off) an Easter egg theme.
        if let Some(m) = eggs::magic(&self.tab_ref().filter) {
            self.tab().filter.clear();
            self.search_due = None;
            self.wear_egg(match m {
                eggs::Magic::Wear(e) => Some(e),
                eggs::Magic::Off => None,
            }, ctx);
        }
        let hidden = self.settings.show_hidden;
        let now = self.now;
        let tab = &mut self.tabs[self.active];
        let listing = tab.search.as_ref().is_some_and(|s| s.listing);
        if listing {
            // A library or a whole subtree filters what it found, like a folder.
        } else if tab.filter.trim().is_empty() {
            self.search_due = None;
            if tab.search.is_some() {
                tab.reload(ctx);
            }
        } else {
            // Here and below (or everywhere), as you type.
            self.search_due = Some(now + 0.18);
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        tab.refilter(hidden);
    }

    pub(super) fn search_box(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, width: f32) {
        let th = self.theme;
        let id = egui::Id::new(BOX_ID);
        let focus = std::mem::take(&mut self.focus_search);
        let roots: Vec<PathBuf> = self.drives.iter().map(|d| d.mount.clone()).collect();
        let listing = self.tab_ref().search.as_ref().is_some_and(|s| s.listing);
        let own_scope = self.tab_ref().search.as_ref().filter(|s| !s.listing).map(|s| s.everywhere);
        let loc = self.tab_ref().loc.clone();
        self.sui.follow(self.active, &loc, own_scope);
        let pc = self.tab_ref().loc == Location::Computer && !listing;
        let in_folder = (self.tab_ref().loc.folder().is_some() || self.tab_ref().loc.shelf().is_some()) && !listing;
        let everywhere = self.sui.everywhere || pc;
        let hint = if listing {
            format!("Filter {}", truncate(&self.tab_ref().title(), 18))
        } else if everywhere {
            "Search everywhere".to_string()
        } else {
            format!("Search {}", truncate(&self.tab_ref().loc.title(), 18))
        };

        // Suggestions for the token being typed, worked out before the box
        // so the keys that pick them don't reach it.
        let had_focus = ctx.memory(|m| m.has_focus(id));
        let over_popup = self.sui.popup.is_some_and(|r| ctx.pointer_latest_pos().is_some_and(|p| r.contains(p)));
        let text_now = self.tab_ref().filter.clone();
        let hints = if had_focus || over_popup { self.search_hints(&text_now) } else { Vec::new() };
        let mut take: Option<String> = None;
        if had_focus && !hints.is_empty() {
            let n = hints.len();
            let (down, up, tab_key, enter) = ctx.input_mut(|i| {
                (
                    i.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
                    i.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
                    i.consume_key(egui::Modifiers::NONE, Key::Tab),
                    self.sui.pick.is_some() && i.consume_key(egui::Modifiers::NONE, Key::Enter),
                )
            });
            if down {
                self.sui.pick = Some(self.sui.pick.map_or(0, |p| (p + 1) % n));
            }
            if up {
                self.sui.pick = Some(self.sui.pick.map_or(n - 1, |p| (p + n - 1) % n));
            }
            if tab_key || enter {
                take = Some(hints[self.sui.pick.unwrap_or(0).min(n - 1)].text.clone());
            }
        }

        let mut text = self.tab_ref().filter.clone();
        let resp = ui.add_sized(vec2(width, 30.0), egui::TextEdit::singleline(&mut text).id(id).hint_text(hint).margin(egui::Margin { left: 10, right: 30, top: 6, bottom: 6 }));
        // The scope button inside the box: here and below, or everywhere.
        let sr = egui::Rect::from_center_size(resp.rect.right_center() - vec2(16.0, 0.0), vec2(22.0, 22.0));
        if in_folder {
            let sresp = ui.interact(sr, id.with("scope"), Sense::click());
            if sresp.hovered() {
                ui.painter().rect_filled(sr, CornerRadius::same(5), th.hover);
            }
            let icon_r = egui::Rect::from_center_size(sr.center(), vec2(14.0, 14.0));
            if self.sui.everywhere {
                icons::paint(ui.painter(), icon_r, Icon::Drive, th.accent);
            } else {
                icons::folder(ui.painter(), icon_r, th.folder);
            }
            let tip = if self.sui.everywhere { "Searching every drive. Click to search only this folder and below." } else { "Searching this folder and everything below it. Click to search every drive." };
            if sresp.on_hover_text(tip).clicked() {
                self.sui.everywhere = !self.sui.everywhere;
                if !self.tab_ref().filter.trim().is_empty() && !listing {
                    self.search_due = Some(self.now);
                }
            }
        } else {
            icons::paint(ui.painter(), egui::Rect::from_center_size(sr.center(), vec2(14.0, 14.0)), Icon::Search, th.text_faint);
        }
        if focus {
            resp.request_focus();
            // Ctrl+F / F3 select what's there, so typing replaces it (hunt A B9).
            let mut st = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
            st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(text.chars().count()))));
            st.store(ctx, id);
        }
        // Searching every drive: start listing them as soon as the box is
        // used, so the first search is quick too.
        if everywhere && !listing && (resp.gained_focus() || focus) {
            crate::search::warm(&roots);
        }
        if resp.changed() {
            self.sui.pick = None;
            self.tab().filter = text.clone();
            self.search_changed(ctx);
        }
        if let Some(t) = take {
            self.sui.pick = None;
            self.tab().filter = t.clone();
            self.search_changed(ctx);
            // Keep typing where the suggestion ended.
            if let Some(mut st) = egui::TextEdit::load_state(ctx, id) {
                st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(t.chars().count()))));
                st.store(ctx, id);
            }
            ctx.memory_mut(|m| m.request_focus(id));
        }
        // Enter: search now (no waiting for the pause in typing).
        let text = self.tab_ref().filter.clone();
        if !listing && resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !text.trim().is_empty() {
            self.search_due = None;
            self.start_typed_search(ctx);
        }
        if resp.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
            // Esc in an empty box leaves an Easter egg theme.
            if self.tab_ref().filter.is_empty() && eggs::active().is_some() {
                self.wear_egg(None, ctx);
            }
            let hidden = self.settings.show_hidden;
            let tab = &mut self.tabs[self.active];
            tab.filter.clear();
            self.search_due = None;
            if tab.search.is_some() && !listing {
                tab.reload(ctx);
            }
            tab.refilter(hidden);
        }
        if let Some(t) = self.search_due {
            if self.now >= t {
                self.search_due = None;
                if !listing {
                    self.start_typed_search(ctx);
                }
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(30));
            }
        }
        let tip = if listing {
            "Filters this list as you type. Filters like type:video or size:>1gb work too."
        } else if everywhere {
            "Searches every drive as you type. Try type:video, size:>1gb, modified:<7d (m is minutes, mo is months), tag:name, fav, in:folder, \"a phrase\", -word."
        } else {
            "Searches this folder and everything below it as you type. Try type:video, size:>1gb, modified:<7d (m is minutes, mo is months), tag:name, fav, in:folder, \"a phrase\", -word."
        };
        // Bug #4: the scope button sits inside the box, so the box counts
        // as hovered too; over the button only the button's tip shows.
        let over_scope = in_folder && ctx.pointer_hover_pos().is_some_and(|p| sr.contains(p));
        let resp = if over_scope { resp } else { resp.on_hover_text(tip) };

        // The suggestions, under the box.
        let show = (resp.has_focus() || over_popup) && (!hints.is_empty() || in_folder);
        let problems = Query::parse(&text, crate::folderinfo::now_secs()).problems;
        if !show || (hints.is_empty() && problems.is_empty() && !text.is_empty()) {
            self.sui.popup = None;
            return;
        }
        let w = resp.rect.width().max(320.0);
        let screen = ctx.screen_rect();
        let x = (resp.rect.left()).min(screen.right() - w - 8.0).max(screen.left() + 4.0);
        let mut chosen: Option<String> = None;
        let mut flip_scope = false;
        let pick = self.sui.pick;
        // Above the box when the toolbar is at the bottom of the window.
        let above = resp.rect.center().y > screen.center().y;
        let (at, corner) = if above { (resp.rect.top() - 4.0, egui::Align2::LEFT_BOTTOM) } else { (resp.rect.bottom() + 4.0, egui::Align2::LEFT_TOP) };
        let area = egui::Area::new(id.with("hints")).order(egui::Order::Foreground).pivot(corner).fixed_pos(egui::pos2(x, at)).show(ctx, |ui| {
            egui::Frame::popup(&ctx.style()).fill(th.card).corner_radius(10).inner_margin(8).show(ui, |ui| {
                ui.set_width(w - 16.0);
                if in_folder {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Search").color(th.text_faint).small());
                        let here = !self.sui.everywhere;
                        if ui.selectable_label(here, "Here and below").clicked() && !here {
                            flip_scope = true;
                        }
                        if ui.selectable_label(!here, "Everywhere").clicked() && here {
                            flip_scope = true;
                        }
                    });
                    if !hints.is_empty() || !problems.is_empty() {
                        ui.separator();
                    }
                }
                for p in &problems {
                    ui.label(RichText::new(format!("Not understood: {p}")).color(th.warn).small());
                }
                for (i, h) in hints.iter().enumerate() {
                    let (r, rr) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::click());
                    if rr.hovered() || pick == Some(i) {
                        ui.painter().rect_filled(r, CornerRadius::same(6), th.hover);
                    }
                    ui.painter().text(r.left_center() + vec2(8.0, 0.0), egui::Align2::LEFT_CENTER, &h.label, egui::FontId::monospace(13.5), th.text);
                    ui.painter().text(r.right_center() - vec2(8.0, 0.0), egui::Align2::RIGHT_CENTER, truncate(&h.detail, 38), egui::FontId::proportional(13.0), th.text_faint);
                    if rr.clicked() {
                        chosen = Some(h.text.clone());
                    }
                }
                if !hints.is_empty() {
                    ui.label(RichText::new("Tab takes a suggestion").color(th.text_faint).small());
                }
            });
        });
        self.sui.popup = Some(area.response.rect);
        if flip_scope {
            self.sui.everywhere = !self.sui.everywhere;
            if !text.trim().is_empty() && !listing {
                self.search_due = Some(self.now);
            }
            ctx.memory_mut(|m| m.request_focus(id));
        }
        if let Some(t) = chosen {
            self.sui.pick = None;
            self.tab().filter = t.clone();
            self.search_changed(ctx);
            if let Some(mut st) = egui::TextEdit::load_state(ctx, id) {
                st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(t.chars().count()))));
                st.store(ctx, id);
            }
            ctx.memory_mut(|m| m.request_focus(id));
        }
    }

    /// Put on an Easter egg theme (None: back to the normal theme). The
    /// egg and the ones found are remembered in settings.
    pub fn wear_egg(&mut self, egg: Option<eggs::Egg>, ctx: &egui::Context) {
        let was = eggs::active();
        eggs::set_active(egg);
        self.sui.egg_note_hidden = false;
        match egg {
            Some(e) => {
                self.theme = e.theme();
                e.apply(ctx);
                self.settings.egg = e.id().to_string();
                if !self.settings.eggs_found.iter().any(|f| f == e.id()) {
                    self.settings.eggs_found.push(e.id().to_string());
                }
                self.toast(e.toast());
            }
            None => {
                self.theme = Theme::named(&self.settings.theme, self.settings.dark);
                self.theme.apply(ctx);
                self.settings.egg.clear();
                if was.is_some() {
                    self.toast("Back to the future: folders with faces again.");
                }
            }
        }
        self.save_soon();
    }

    /// The note across the top while an egg is worn: what this folder's
    /// icon is hiding, and the way back.
    pub(super) fn egg_banner(&mut self, ctx: &egui::Context) {
        let Some(egg) = eggs::active() else { return };
        if self.sui.egg_note_hidden {
            return;
        }
        let th = self.theme;
        let name = self.tab_ref().loc.title();
        let size = self.current_summary().map(|(_, s)| s.size_label());
        let line = egg.banner(&name, size.as_deref());
        let mut out = (false, false);
        egui::TopBottomPanel::top("egg-note").frame(egui::Frame::new().fill(th.card).inner_margin(egui::Margin::symmetric(10, 4)).stroke(egui::Stroke::new(1.0_f32, th.line))).show(ctx, |ui| {
            out = eggs::banner(ui, egg, &th, &line);
        });
        if out.0 {
            self.wear_egg(None, ctx);
        } else if out.1 {
            self.sui.egg_note_hidden = true;
        }
    }

    /// Suggestions for what's typed: tags and people from the store, and
    /// this folder's subfolders for `in:`.
    fn search_hints(&self, text: &str) -> Vec<query::Hint> {
        let tags: Vec<String> = self.labels.tags.iter().map(|(t, _)| t.name.clone()).collect();
        let people: Vec<String> = self.labels.people.iter().map(|(_, n, _)| n.clone()).collect();
        let t = self.tab_ref();
        let folders: Vec<String> = if t.search.is_none() { t.entries.iter().filter(|e| e.is_dir).take(300).map(|e| e.name.clone()).collect() } else { Vec::new() };
        query::hints(text, &tags, &people, &folders, crate::folderinfo::now_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_resets_when_the_box_moves() {
        // Hunt A B11: Everywhere stuck to later searches in other folders and tabs.
        let a = Location::Folder(PathBuf::from("/a"));
        let b = Location::Folder(PathBuf::from("/b"));
        let mut s = SearchUi::default();
        s.follow(0, &a, None);
        s.everywhere = true; // the scope button
        s.follow(0, &a, Some(false)); // same place: kept, even while the old search shows
        assert!(s.everywhere);
        s.follow(0, &b, None);
        assert!(!s.everywhere, "another folder: back to here and below");
        s.everywhere = true;
        s.follow(1, &b, None);
        assert!(!s.everywhere, "another tab too");
        s.follow(0, &a, Some(true));
        assert!(s.everywhere, "a tab showing an everywhere search keeps that scope");
    }

    #[test]
    fn type_ahead_can_start_with_m() {
        // Hunt A A6.
        assert!(type_ahead_takes("m", false));
        assert!(type_ahead_takes("M", false));
        assert!(!type_ahead_takes("m", true), "M mutes a playing hover preview");
        assert!(type_ahead_takes("mo", true));
        assert!(!type_ahead_takes("", false) && !type_ahead_takes(" ", false));
    }

    #[test]
    fn a_search_shows_over_the_space_screen() {
        // Hunt A B8: results stayed under "What's using space".
        let d = std::env::temp_dir().join(format!("trees-searchbox-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let mut t = Tab::new(Location::Folder(d.clone()));
        t.view = TabView::Space;
        let ctx = egui::Context::default();
        t.start_search("x".into(), Matcher::new("x"), false, &ctx, &[]);
        assert_eq!(t.view, TabView::Files);
        assert!(t.search.as_ref().is_some_and(|s| !s.everywhere));
        t.start_search("x".into(), Matcher::new("x"), true, &ctx, &[d.clone()]);
        assert!(t.search.as_ref().is_some_and(|s| s.everywhere), "kept per search for the breadcrumb");
        let _ = std::fs::remove_dir_all(&d);
    }
}
