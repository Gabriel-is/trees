//! Looking at a picture and changing it (`picture.rs` does the work). It has
//! the whole window while it's open, so that no key meant for it reaches the
//! files behind it.

pub(super) mod drawing;

use std::sync::mpsc::TryRecvError;

use super::*;
use crate::labels::Labels;
use crate::picture::{self, Edit, Format, History, Opened};
use crate::tone::{Slider, Tone, SLIDERS};

/// Longest side of the copy that's shown while editing.
const SHOWN_SIDE: u32 = 4096;
/// And while a slider moves, to keep up with it.
const ROUGH_SIDE: u32 = 1400;
/// How near the mouse has to be to an edge to take it.
const GRIP: f32 = 12.0;

/// The picture, the copy that's shown, and the rough one.
type Loaded = (Opened, Arc<image::RgbaImage>, Arc<image::RgbaImage>);

/// What was drawn: the changes, and whether from the rough copy.
type Drawn = (Edit, bool);

/// The picture turned and cropped, before light and color.
type Placed = (Drawn, Arc<image::RgbaImage>);

fn no_bigger(img: &Arc<image::RgbaImage>, side: u32) -> Arc<image::RgbaImage> {
    let (w, h) = img.dimensions();
    if w.max(h) <= side {
        return img.clone();
    }
    let by = side as f32 / w.max(h) as f32;
    Arc::new(image::imageops::thumbnail(&**img, ((w as f32 * by) as u32).max(1), ((h as f32 * by) as u32).max(1)))
}

pub(super) struct PictureUi {
    path: PathBuf,
    /// The other pictures here, in the order they show.
    others: Vec<PathBuf>,
    opening: Option<Receiver<Result<Loaded, String>>>,
    /// Gone when this picture is left: then it isn't read anymore.
    _wanted: Arc<()>,
    /// A box had the keys in the last frame (Esc takes them away first).
    typing: bool,
    picture: Option<Loaded>,
    error: Option<String>,
    /// The file's size and date when it was opened or saved.
    stamp: Option<(u64, std::time::SystemTime)>,
    history: History,
    saved: Edit,
    /// While a slider moves: shown, not in the history yet.
    draft: Option<Edit>,
    /// A slider is held this frame.
    held: bool,
    /// The same, as of the last frame.
    holding: bool,
    /// The slider the draft is from.
    drafted: Option<egui::Id>,
    /// The slider clicked last, and where.
    clicked: Option<(egui::Id, egui::Pos2)>,
    /// Light and color are left out while the button is down.
    before: bool,
    color_open: bool,
    draw: drawing::Draw,
    texture: Option<(Drawn, egui::TextureHandle)>,
    placed: Option<Placed>,
    drawing: Option<Receiver<(Drawn, Placed, egui::ColorImage)>>,
    /// The crop being chosen, and the shape it keeps (width to height).
    crop: Option<[f32; 4]>,
    shape: Option<f32>,
    grip: Option<Grip>,
    /// The size being typed.
    size: Option<(String, String)>,
    /// Points per pixel; none: all of it fits.
    zoom: Option<f32>,
    pan: egui::Vec2,
    saving: Option<Receiver<Result<Saved, String>>>,
    /// What the last save did, for agents.
    last: Option<Result<PathBuf, String>>,
    /// Its text came out softer than it showed.
    soft: bool,
    /// What the person already has in a copy.
    kept: Option<Edit>,
    leaving: Option<Leave>,
    /// Saved with something blacked out, and it still says where it was taken:
    /// this file's name, until the person has seen the message.
    says_where: Option<String>,
    /// The shared tags (`labels::db_path`).
    labels: PathBuf,
}

impl PictureUi {
    /// Light and color the picture could do with.
    fn auto(&self, e: &Edit) -> Tone {
        let Some((_, _, rough)) = &self.picture else { return e.tone };
        let mut place = e.clone();
        let _ = place.resize(None);
        // Small enough to do here, at once.
        e.tone.auto(&place.place(&no_bigger(rough, 600)))
    }

    fn color_panel(&mut self, ui: &mut egui::Ui, th: &Theme) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let mut now = None;
            ui.horizontal_wrapped(|ui| {
                let e = self.history.now();
                if ui.button("Auto").on_hover_text("Light and contrast, from the picture itself").clicked() {
                    now = Some(self.auto(e));
                }
                if ui.button("Black and white").clicked() {
                    let mut t = e.tone;
                    t.set(Slider::Saturation, -100.0);
                    t.set(Slider::Sepia, 0.0);
                    now = Some(t);
                }
                let some = e.tone != Tone::default();
                if ui.add_enabled(some, egui::Button::new("Reset")).clicked() {
                    now = Some(Tone::default());
                }
                self.before = ui.add_enabled(some, egui::Button::new("Before")).on_hover_text("Hold to see it without these").is_pointer_button_down_on();
            });
            if let Some(t) = now {
                self.change(|e| e.tone = t);
            }
            ui.add_space(6.0);
            ui.spacing_mut().slider_width = (ui.available_width() - 62.0).max(60.0);
            for s in SLIDERS {
                let mut v = self.draft.as_ref().unwrap_or(self.history.now()).tone.get(s);
                ui.label(RichText::new(s.label()).color(th.text_weak));
                let r = ui.add(egui::Slider::new(&mut v, s.least()..=100.0).fixed_decimals(0).step_by(1.0)).on_hover_text("Double-click: back to 0");
                // The slider itself only knows about dragging.
                let (click, double, at) = ui.input(|i| (i.pointer.primary_clicked(), i.pointer.button_double_clicked(egui::PointerButton::Primary), i.pointer.interact_pos()));
                let mut twice = false;
                if let Some(at) = at.filter(|at| click && r.contains_pointer() && r.rect.contains(*at)) {
                    // Two quick clicks at different places are two values.
                    twice = double && self.clicked.is_some_and(|(id, was)| id == r.id && was.distance(at) < 6.0);
                    self.clicked = Some((r.id, at));
                }
                if twice {
                    v = 0.0;
                    // Or the number's box would put back what it shows.
                    r.surrender_focus();
                    ui.data_mut(|d| d.remove::<String>(r.id));
                }
                if r.changed() || twice {
                    let mut e = self.drafting(r.id);
                    e.tone.set(s, v);
                    self.draft = Some(e);
                }
                self.held |= r.dragged() || r.has_focus();
            }
        });
    }

    fn canvas(&mut self, ui: &mut egui::Ui, th: &Theme) {
        let p = self;
        let (area, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        let middle = |text: &str| {
            ui.painter().text(area.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(15.0), th.text_weak);
        };
        if let Some(e) = &p.error {
            return middle(&format!("Can't show this picture: {e}"));
        }
        let Some(((drawn, _), tex)) = &p.texture else { return middle("Opening…") };
        // Sizes come from what's drawn, which may be a moment behind.
        let mut shape = drawn.clone();
        if p.crop.is_none() {
            shape.sized_like(p.history.now());
        }
        let (w, h) = shape.size_of(p.picture.as_ref().map_or((1, 1), |p| p.0.pixels.dimensions()));
        let real = vec2(w as f32, h as f32) / ui.ctx().pixels_per_point();
        let room = area.shrink(if p.crop.is_some() { 28.0 } else { 8.0 }).size().max(vec2(1.0, 1.0));
        let fit = (room.x / real.x).min(room.y / real.y).min(1.0);
        if p.crop.is_none() {
            let (wheel, pinch, mouse) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta(), i.pointer.hover_pos()));
            let by = pinch * (wheel / 300.0).exp();
            if let (true, Some(m)) = (resp.hovered() && (by - 1.0).abs() > 1e-4, mouse) {
                let old = p.zoom.unwrap_or(fit);
                let new = (old * by).clamp(fit.min(1.0), 16.0);
                // What's under the mouse stays there.
                p.pan = (m - area.center()) * (1.0 - new / old) + p.pan * (new / old);
                p.zoom = (new > fit * 1.001).then_some(new);
            }
            if resp.dragged() && !p.draws(&resp) {
                p.pan += resp.drag_delta();
            }
            if resp.double_clicked() && !p.draw.open {
                (p.zoom, p.pan) = (if p.zoom.is_some() { None } else { Some(1.0) }, egui::Vec2::ZERO);
            }
        }
        let size = real * p.zoom.unwrap_or(fit);
        let slack = ((size - area.size()) / 2.0).max(egui::Vec2::ZERO);
        p.pan = p.pan.clamp(-slack, slack);
        let rect = egui::Rect::from_center_size(area.center() + p.pan, size);
        let painter = ui.painter_at(area);
        painter.image(tex.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
        let Some(crop) = p.crop else {
            let view = drawing::View { rect, edit: shape, whole: p.pixels() };
            p.draw_on(ui, &resp, &painter, &view, th);
            return;
        };
        let to_screen = |[l, t, r, b]: [f32; 4]| egui::Rect::from_min_max(rect.min + vec2(l * size.x, t * size.y), rect.min + vec2(r * size.x, b * size.y));
        let part = |q: egui::Pos2| [((q.x - rect.min.x) / size.x).clamp(0.0, 1.0), ((q.y - rect.min.y) / size.y).clamp(0.0, 1.0)];
        let c = to_screen(crop);
        let sides = |q: egui::Pos2| {
            let near = c.expand(GRIP).contains(q);
            let s = [near && (q.x - c.left()).abs() < GRIP, near && (q.y - c.top()).abs() < GRIP, near && (q.x - c.right()).abs() < GRIP, near && (q.y - c.bottom()).abs() < GRIP];
            [s[0] && !s[2], s[1] && !s[3], s[2], s[3]]
        };
        if resp.drag_started() {
            if let Some(q) = ui.input(|i| i.pointer.press_origin()) {
                let s = sides(q);
                // On an edge: that edge. Inside: all of it. Outside: a new one.
                p.grip = Some(if s.contains(&true) || c.contains(q) {
                    Grip { sides: s, at: part(q), from: crop }
                } else {
                    let [x, y] = part(q);
                    Grip { sides: [false, false, true, true], at: [x, y], from: [x, y, x, y] }
                });
            }
        }
        if let (Some(g), Some(q)) = (p.grip, resp.interact_pointer_pos().filter(|_| resp.dragged())) {
            let now = part(q);
            let (dx, dy) = (now[0] - g.at[0], now[1] - g.at[1]);
            let f = g.from;
            p.crop = Some(if g.sides.contains(&true) {
                let d = [dx, dy, dx, dy];
                let mut n = [0, 1, 2, 3].map(|i| if g.sides[i] { f[i] + d[i] } else { f[i] });
                // Pulled past the other side: that's the one that moves now.
                let mut moved = g.sides;
                if n[0] > n[2] {
                    n.swap(0, 2);
                    moved.swap(0, 2);
                }
                if n[1] > n[3] {
                    n.swap(1, 3);
                    moved.swap(1, 3);
                }
                fitted(n, p.shape.map(|s| s * h as f32 / w.max(1) as f32), moved)
            } else {
                let (dx, dy) = (dx.clamp(-f[0], 1.0 - f[2]), dy.clamp(-f[1], 1.0 - f[3]));
                [f[0] + dx, f[1] + dy, f[2] + dx, f[3] + dy]
            });
        }
        if resp.drag_stopped() {
            p.grip = None;
        }
        if let Some(q) = resp.hover_pos() {
            let s = p.grip.map_or_else(|| sides(q), |g| g.sides);
            let (x, y) = (s[0] || s[2], s[1] || s[3]);
            ui.ctx().set_cursor_icon(match (x, y) {
                (true, true) if (s[0] && s[1]) || (s[2] && s[3]) => egui::CursorIcon::ResizeNwSe,
                (true, true) => egui::CursorIcon::ResizeNeSw,
                (true, false) => egui::CursorIcon::ResizeHorizontal,
                (false, true) => egui::CursorIcon::ResizeVertical,
                _ if c.contains(q) => egui::CursorIcon::Move,
                _ => egui::CursorIcon::Crosshair,
            });
        }
        let c = to_screen(p.crop.unwrap_or(crop));
        let dim = Color32::from_black_alpha(150);
        for r in [
            egui::Rect::from_min_max(rect.min, egui::pos2(rect.right(), c.top())),
            egui::Rect::from_min_max(egui::pos2(rect.left(), c.bottom()), rect.max),
            egui::Rect::from_min_max(egui::pos2(rect.left(), c.top()), c.left_bottom()),
            egui::Rect::from_min_max(c.right_top(), egui::pos2(rect.right(), c.bottom())),
        ] {
            painter.rect_filled(r, CornerRadius::ZERO, dim);
        }
        let thin = Stroke::new(1.0_f32, Color32::from_white_alpha(90));
        for i in 1..3 {
            let f = i as f32 / 3.0;
            painter.vline(c.left() + c.width() * f, c.y_range(), thin);
            painter.hline(c.x_range(), c.top() + c.height() * f, thin);
        }
        painter.rect_stroke(c, CornerRadius::ZERO, Stroke::new(1.5_f32, Color32::WHITE), egui::StrokeKind::Middle);
        for q in [c.left_top(), c.right_top(), c.left_bottom(), c.right_bottom()] {
            painter.rect_filled(egui::Rect::from_center_size(q, vec2(10.0, 10.0)), CornerRadius::same(2), Color32::WHITE);
        }
    }
}

struct Saved {
    at: PathBuf,
    edit: Edit,
    /// None: it's a copy.
    stamp: Option<(u64, std::time::SystemTime)>,
    by_agent: bool,
    /// What didn't come along to the changed file.
    notes: Vec<String>,
    /// `Opened::still_says_where`
    says_where: bool,
    /// `Edit::soft_text`
    soft: bool,
}

#[derive(Clone, PartialEq)]
enum Leave {
    Close,
    Open(PathBuf),
    Quit,
}

/// Which sides of the crop move with the mouse, and where from.
#[derive(Clone, Copy)]
struct Grip {
    sides: [bool; 4],
    at: [f32; 2],
    from: [f32; 4],
}

fn stamp(p: &Path) -> Option<(u64, std::time::SystemTime)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// What a thread sent. One that died counts as an answer too: the screen
/// must not wait for it forever.
fn answer<T>(rx: &mut Option<Receiver<T>>, died: impl FnOnce() -> Option<T>) -> Option<T> {
    match rx.as_ref()?.try_recv() {
        Ok(v) => {
            *rx = None;
            Some(v)
        }
        Err(TryRecvError::Disconnected) => {
            *rx = None;
            died()
        }
        Err(TryRecvError::Empty) => None,
    }
}

impl PictureUi {
    fn open(path: PathBuf, others: Vec<PathBuf>, ctx: &egui::Context) -> Self {
        // Before reading: a change in between is then noticed when saving.
        let stamp = stamp(&path);
        let (tx, rx) = channel();
        let (p, c) = (path.clone(), ctx.clone());
        let wanted = Arc::new(());
        let still = Arc::downgrade(&wanted);
        std::thread::spawn(move || {
            // Passed by while an arrow key was held.
            if still.strong_count() == 0 {
                return;
            }
            let bytes = picture::read(&p);
            crate::layers::get_font();
            // One at a time: holding an arrow key mustn't fill the memory.
            // Not while reading: a slow drive would hold up the others.
            static READING: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _one = READING.lock().unwrap_or_else(|e| e.into_inner());
            if still.strong_count() == 0 {
                return;
            }
            let r = bytes.and_then(|b| picture::decode(&b)).map(|o| {
                let small = no_bigger(&o.pixels, SHOWN_SIDE);
                let rough = no_bigger(&small, ROUGH_SIDE);
                (o, small, rough)
            });
            let _ = tx.send(r.map_err(|e| format!("{e:#}")));
            c.request_repaint();
        });
        PictureUi {
            labels: crate::labels::db_path(),
            stamp,
            path,
            others,
            opening: Some(rx),
            _wanted: wanted,
            typing: false,
            picture: None,
            error: None,
            history: History::default(),
            saved: Edit::default(),
            draft: None,
            held: false,
            holding: false,
            draw: Default::default(),
            drafted: None,
            clicked: None,
            before: false,
            color_open: false,
            texture: None,
            placed: None,
            drawing: None,
            crop: None,
            shape: None,
            grip: None,
            size: None,
            zoom: None,
            pan: egui::Vec2::ZERO,
            saving: None,
            last: None,
            soft: false,
            kept: None,
            leaving: None,
            says_where: None,
        }
    }

    fn changed(&self) -> bool {
        self.draft.as_ref().unwrap_or(self.history.now()) != &self.saved
    }

    /// Changes the person would lose.
    fn unsaved(&self) -> bool {
        self.changed() && self.kept.as_ref() != Some(self.history.now())
    }

    /// What a slider changes. Another slider than before: a step of its own
    /// to undo.
    fn drafting(&mut self, slider: egui::Id) -> Edit {
        if self.drafted.is_some_and(|d| d != slider) {
            self.settle();
        }
        self.drafted = Some(slider);
        self.draft.as_ref().unwrap_or(self.history.now()).clone()
    }

    /// A slider that's still held counts as let go.
    fn settle(&mut self) {
        self.drafted = None;
        if let Some(e) = self.draft.take() {
            self.history.change(e);
        }
    }

    /// In the middle of something by hand.
    fn busy(&self) -> bool {
        self.asks() || self.holding || self.draw.making.is_some() || self.draw.adding.is_some() || self.crop.is_some() || self.draft.is_some() || self.size.is_some() || self.leaving.is_some()
    }

    /// A question or a message is up that waits for an answer.
    fn asks(&self) -> bool {
        self.saving.is_none() && (self.leaving.is_some() || self.says_where.is_some())
    }

    /// Not to be closed yet: it has changes, or something the person must see.
    fn holds(&self) -> bool {
        self.unsaved() || self.saving.is_some() || self.says_where.is_some()
    }

    /// Where they were going when they saved. Waits until the message is seen:
    /// a window that closes would take it along.
    fn go_on(&mut self) -> Option<Leave> {
        if self.says_where.is_some() { None } else { self.leaving.take() }
    }

    /// The message about the place. It goes only by its button, so an Esc or
    /// Enter meant for something else doesn't close it. True: seen.
    fn place_message(&mut self, ctx: &egui::Context, th: &Theme) -> bool {
        let Some(name) = &self.says_where else { return false };
        let mut seen = false;
        modal(ctx, th, "picture-place", |ui| {
            ui.heading("This picture still says where it was taken");
            ui.add_space(6.0);
            ui.label(format!("You blacked something out in {name}, but the place the camera wrote down is still in the file. Anyone you send it to can read it."));
            ui.add_space(4.0);
            ui.label("To share it without the place, use Save a copy and send the copy.");
            ui.add_space(12.0);
            seen = ui.add(egui::Button::new(RichText::new("Got it").color(Color32::WHITE)).fill(th.accent)).clicked();
        });
        if seen {
            self.says_where = None;
        }
        seen
    }

    /// What's on screen: with the crop tool open, all of the picture.
    fn showing(&self) -> Edit {
        let mut e = self.draft.as_ref().unwrap_or(self.history.now()).clone();
        let _ = e.resize(None);
        if self.crop.is_some() {
            e.uncrop();
        }
        if self.before {
            e.tone = Tone::default();
        }
        e
    }

    fn change(&mut self, f: impl FnOnce(&mut Edit)) {
        let mut e = self.history.now().clone();
        f(&mut e);
        self.history.change(e);
        self.size = None;
    }

    fn pixels(&self) -> (u32, u32) {
        self.picture.as_ref().map_or((0, 0), |p| p.0.pixels.dimensions())
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(r) = answer(&mut self.opening, || Some(Err("it couldn't be read".into()))) {
            match r {
                Ok(p) => self.picture = Some(p),
                Err(e) => self.error = Some(e),
            }
        }
        let drawn = answer(&mut self.drawing, || {
            self.error = Some("it couldn't be drawn".into());
            None
        });
        if let Some((what, placed, img)) = drawn {
            self.placed = Some(placed);
            self.texture = Some((what, ctx.load_texture("picture", img, egui::TextureOptions::LINEAR)));
        }
        let want = (self.showing(), self.draft.is_some());
        if let (Some((_, small, rough)), None, None) = (&self.picture, &self.drawing, &self.error) {
            if self.texture.as_ref().is_none_or(|t| t.0 != want) {
                let (tx, rx) = channel();
                let (from, c) = (if want.1 { rough } else { small }.clone(), ctx.clone());
                let mut place = want.clone();
                place.0.tone = Tone::default();
                // Only light or color changed: the rest is there already.
                let ready = self.placed.clone().filter(|p| p.0 == place);
                std::thread::spawn(move || {
                    let placed = ready.unwrap_or_else(|| (place.clone(), Arc::new(place.0.place(&from))));
                    let mut img = (*placed.1).clone();
                    let long = img.width().max(img.height()) as f32;
                    want.0.tone.apply(&mut img, long);
                    let size = [img.width() as usize, img.height() as usize];
                    let _ = tx.send((want, placed, egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw())));
                    c.request_repaint();
                });
                self.drawing = Some(rx);
            }
        }
    }

    /// Takes in that it's been saved: what to tell the person.
    fn was_saved(&mut self, s: Saved) -> Vec<String> {
        let over = s.stamp.is_some();
        if s.says_where {
            self.says_where = Some(s.at.file_name().unwrap_or_default().to_string_lossy().into_owned());
        }
        let name = s.at.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut told = vec![if over { format!("Saved {name}. The one before is in the Recycle Bin.") } else { format!("Saved a copy: {name}") }];
        told.extend(s.notes);
        if s.soft {
            told.push("The very big text in it is a little softer than it looks here.".into());
        }
        (self.last, self.soft) = (Some(Ok(s.at)), s.soft);
        if over {
            (self.saved, self.stamp) = (s.edit, s.stamp);
        } else if !s.by_agent {
            self.kept = Some(s.edit);
        }
        told
    }

    /// What agents see of it.
    fn state(&self) -> serde_json::Value {
        let p = self;
        let (w, h) = p.history.now().size_of(p.pixels());
        serde_json::json!({
            "path": p.path, "opening": p.opening.is_some(), "error": p.error, "width": w, "height": h,
            "color": SLIDERS.iter().map(|s| (s.id().to_string(), p.history.now().tone.get(*s).into())).filter(|(_, v): &(String, serde_json::Value)| v.as_f64() != Some(0.0)).collect::<serde_json::Map<_, _>>(),
            "layers": drawing::listed(p.history.now()), "adding_picture": p.draw.adding.is_some(),
            "unsaved_changes": p.changed(), "last_saved": p.last.as_ref().and_then(|l| l.as_ref().ok()), "saved_text_is_softer": p.soft && matches!(p.last, Some(Ok(_))), "save_error": p.last.as_ref().and_then(|l| l.as_ref().err()), "can_undo": p.history.can_undo(), "can_redo": p.history.can_redo(), "saving": p.saving.is_some(),
        })
    }

    /// Agents may save a copy, never over the picture itself.
    fn save_agents_copy(&mut self, kind: &str, ctx: &egui::Context) -> Option<Result<(), String>> {
        let f = Format::of(Path::new(&format!("x.{kind}")))?;
        Some(self.save(Some(f), true, ctx))
    }

    /// Writes the file on a thread. `copy`: beside the original, as that kind.
    fn save(&mut self, copy: Option<Format>, by_agent: bool, ctx: &egui::Context) -> Result<(), String> {
        self.settle();
        if self.crop.is_some() {
            return Err("Finish the crop first, or cancel it.".into());
        }
        if copy.is_none() && !self.changed() {
            return Ok(());
        }
        let Some((opened, _, _)) = &self.picture else { return Err("The picture isn't open yet.".into()) };
        if self.saving.is_some() {
            return Err("It's being saved already.".into());
        }
        let format = match copy {
            Some(f) => f,
            None if opened.moving => return Err("This picture moves, and saving would keep only its first frame. Save a copy instead.".into()),
            None => Format::of(&self.path).ok_or("trees can't save this kind. Save a copy as JPG or PNG instead.")?,
        };
        let (opened, edit, path, was, labels, c) = (opened.clone(), self.history.now().clone(), self.path.clone(), self.stamp, self.labels.clone(), ctx.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let r = write(&opened, &edit, &path, format, copy.is_some(), was, &labels).map(|(at, notes)| Saved { says_where: copy.is_none() && opened.still_says_where(&edit, format), by_agent, stamp: copy.is_none().then(|| stamp(&at)).flatten(), at, soft: edit.soft_text(opened.pixels.dimensions()), edit, notes });
            let _ = tx.send(r.map_err(|e| format!("{e:#}")));
            c.request_repaint();
        });
        self.saving = Some(rx);
        Ok(())
    }
}

fn write(opened: &Opened, edit: &Edit, path: &Path, format: Format, copy: bool, was: Option<(u64, std::time::SystemTime)>, labels: &Path) -> anyhow::Result<(PathBuf, Vec<String>)> {
    let dir = path.parent().ok_or_else(|| anyhow::anyhow!("no folder to save in"))?;
    anyhow::ensure!(copy || format.keeps_see_through() || opened.pixels.pixels().all(|p| p[3] == 255), "its see-through parts would turn white. Save a PNG copy instead");
    let bytes = picture::encode(opened, edit, format, !copy)?;
    if copy {
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        return Ok((fileops::write_new(dir, &format!("{stem} (edited).{}", format.extension()), &bytes)?, Vec::new()));
    }
    anyhow::ensure!(stamp(path) == was, "another program changed {} since it was opened. Save a copy instead", path.display());
    // Tags belong to what's in a file, so they're put on the new contents.
    // No store yet: nothing has a tag.
    let store = labels.is_file().then(|| Labels::open_at(labels).and_then(|l| Ok((l.hash_for(path)?, l))));
    fileops::write_over(path, &bytes)?;
    let labels = store.and_then(|s| {
        let carry = || {
            let (old, l) = s?;
            l.carry(&old, &l.hash_for(path)?)?;
            l.people_in(&old)
        };
        match carry() {
            Ok(people) if people.is_empty() => None,
            Ok(_) => Some("The people named in it have to be named again."),
            Err(_) => Some("Its tags couldn't be moved to the changed picture."),
        }
    });
    let mut told: Vec<String> = labels.map(String::from).into_iter().collect();
    told.extend(opened.not_kept(format));
    Ok((path.to_path_buf(), told))
}

/// Keeps a crop inside the picture, and in the shape asked for. `shape`:
/// width to height, as parts of the picture. `hold`: the sides that moved.
fn fitted([l, t, r, b]: [f32; 4], shape: Option<f32>, moved: [bool; 4]) -> [f32; 4] {
    const LEAST: f32 = 0.01;
    let (mut l, mut r) = (l.min(r).clamp(0.0, 1.0 - LEAST), l.max(r).clamp(LEAST, 1.0));
    let (mut t, mut b) = (t.min(b).clamp(0.0, 1.0 - LEAST), t.max(b).clamp(LEAST, 1.0));
    if r - l < LEAST {
        if moved[0] { l = (r - LEAST).max(0.0) } else { r = (l + LEAST).min(1.0) }
    }
    if b - t < LEAST {
        if moved[1] { t = (b - LEAST).max(0.0) } else { b = (t + LEAST).min(1.0) }
    }
    if let Some(shape) = shape.filter(|s| s.is_finite() && *s > 0.0) {
        // Only up or down was pulled: the width follows. Else the height does.
        let (mut w, mut h) = if (moved[1] || moved[3]) && !(moved[0] || moved[2]) { ((b - t) * shape, b - t) } else { (r - l, (r - l) / shape) };
        let (room_w, room_h) = (if moved[0] { r } else { 1.0 - l }, if moved[1] { b } else { 1.0 - t });
        let by = (room_w / w).min(room_h / h).min(1.0);
        (w, h) = (w * by, h * by);
        if moved[0] { l = r - w } else { r = l + w }
        if moved[1] { t = b - h } else { b = t + h }
    }
    [l.max(0.0), t.max(0.0), r.min(1.0), b.min(1.0)]
}

impl App {
    /// Pictures trees can show open here; others in their own program.
    pub(super) fn opens_here(p: &Path) -> bool {
        entries::DECODABLE_IMAGE_EXT.contains(&entries::ext_of(&p.to_string_lossy()).as_str())
    }

    /// False: the person is asked about the one that's open first.
    pub(super) fn open_picture(&mut self, path: PathBuf, ctx: &egui::Context) -> bool {
        // That menu isn't drawn while a picture is open, so nothing could close it.
        self.fallback = None;
        if let Some(p) = &mut self.picture {
            p.settle();
            if p.path == path && p.error.is_none() {
                return true;
            }
            if p.unsaved() || p.saving.is_some() {
                p.leaving = Some(Leave::Open(path));
                return false;
            }
        }
        let t = self.tab_ref();
        let only = |v: Vec<&entries::Entry>| v.into_iter().filter(|e| !e.is_dir && Self::opens_here(&e.path)).map(|e| e.path.clone()).collect::<Vec<PathBuf>>();
        // Several selected: those. Else all that show.
        let mut others = only(t.selected_entries());
        if others.len() < 2 || !others.contains(&path) {
            others = only(t.visible.iter().filter_map(|&i| t.entries.get(i)).collect());
        }
        // The list behind may have changed meanwhile: then the one from before.
        let others = match self.picture.take() {
            Some(p) if !others.contains(&path) => p.others,
            _ => others,
        };
        for p in [&mut self.hover, &mut self.pane_player].into_iter().flatten() {
            p.stop();
        }
        self.picture = Some(PictureUi::open(path, others, ctx));
        true
    }

    /// Starts with the crop tool open (captures).
    pub(super) fn crop_picture(&mut self) {
        if let Some(p) = &mut self.picture {
            p.crop = Some([0.2, 0.15, 0.8, 0.85]);
        }
    }

    /// Starts with the sliders open (captures).
    pub(super) fn color_picture(&mut self) {
        if let Some(p) = &mut self.picture {
            p.color_open = true;
        }
    }

    /// Starts with the drawing tools open (captures).
    pub(super) fn draw_picture(&mut self) {
        if let Some(p) = &mut self.picture {
            p.draw.open = true;
        }
    }

    /// True: it's closed, or there was none. Else the person is asked.
    fn leave_picture(&mut self, how: Leave, ctx: &egui::Context) -> bool {
        if let Some(p) = &mut self.picture {
            p.settle();
        }
        match &mut self.picture {
            Some(p) if p.holds() => {
                p.leaving = Some(how);
                false
            }
            _ => {
                self.left_picture(how, ctx);
                true
            }
        }
    }

    fn left_picture(&mut self, how: Leave, ctx: &egui::Context) {
        if let Leave::Open(path) = how {
            if let Some(p) = &mut self.picture {
                p.saved = p.history.now().clone(); // not asked about again
            }
            self.open_picture(path, ctx);
            return;
        }
        let last = self.picture.take().map(|p| p.path);
        self.tab().dirty_since.get_or_insert(0.0);
        if let Some(p) = last {
            self.thumbs.forget(&p);
        }
        if how == Leave::Quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// The window is being closed: true if a picture has changes to ask about.
    pub(super) fn picture_holds_window(&mut self) -> bool {
        let Some(p) = &mut self.picture else { return false };
        p.settle();
        if !p.holds() {
            return false;
        }
        p.leaving = Some(Leave::Quit);
        true
    }

    fn step_picture(&mut self, by: isize, ctx: &egui::Context) {
        let Some(p) = &self.picture else { return };
        let Some(i) = p.others.iter().position(|o| *o == p.path) else { return };
        if let Some(next) = i.checked_add_signed(by).and_then(|i| p.others.get(i)).cloned() {
            self.leave_picture(Leave::Open(next), ctx);
        }
    }

    fn save_picture(&mut self, copy: Option<Format>, ctx: &egui::Context) {
        if let Some(Err(e)) = self.picture.as_mut().map(|p| p.save(copy, false, ctx)) {
            if let Some(p) = &mut self.picture {
                p.leaving = None;
            }
            self.toast(e);
        }
    }

    fn poll_picture(&mut self, ctx: &egui::Context) {
        let Some(p) = &mut self.picture else { return };
        p.poll(ctx);
        if let Some(t) = p.poll_drawing() {
            self.toast(t);
        }
        let Some(p) = &mut self.picture else { return };
        let Some(r) = answer(&mut p.saving, || Some(Err("something went wrong".into()))) else { return };
        match r {
            Ok(s) => {
                self.thumbs.forget(&s.at);
                let told = p.was_saved(s);
                let leaving = p.go_on();
                for t in told {
                    self.toast(t);
                }
                // Asks again if there's still something to lose.
                if let Some(how) = leaving {
                    self.leave_picture(how, ctx);
                }
            }
            Err(e) => {
                p.last = Some(Err(e.clone()));
                if p.leaving.take() == Some(Leave::Quit) {
                    crate::update::dont_restart();
                }
                self.toast(format!("Couldn't save: {e}"));
            }
        }
    }

    pub(super) fn picture_view(&mut self, ctx: &egui::Context, asking: bool, own: bool) {
        self.poll_picture(ctx);
        let th = self.theme;
        if !asking {
            self.picture_keys(ctx);
        }
        egui::TopBottomPanel::top("picture-bar").frame(egui::Frame::new().fill(th.sidebar).inner_margin(egui::Margin::symmetric(10, 8))).show(ctx, |ui| self.picture_bar(ui, ctx));
        if let Some(p) = &mut self.picture {
            p.before = false;
        }
        if let Some(p) = self.picture.as_mut().filter(|p| p.color_open && p.crop.is_none() && p.picture.is_some()) {
            let wide = 250.0_f32.min(ctx.screen_rect().width() * 0.45);
            let frame = egui::Frame::new().fill(th.panel).inner_margin(egui::Margin::same(12));
            egui::SidePanel::right("picture-color").resizable(false).exact_width(wide).frame(frame).show(ctx, |ui| p.color_panel(ui, &th));
        }
        if let Some(p) = self.picture.as_mut().filter(|p| p.draw.open && p.crop.is_none() && p.picture.is_some()) {
            let wide = 270.0_f32.min(ctx.screen_rect().width() * 0.45);
            let frame = egui::Frame::new().fill(th.panel).inner_margin(egui::Margin::same(12));
            egui::SidePanel::right("picture-draw").resizable(false).exact_width(wide).frame(frame).show(ctx, |ui| p.draw_panel(ui, &th));
            let dropped = ctx.input(|i| i.raw.dropped_files.iter().find_map(|f| f.path.clone()));
            if let Some(f) = dropped.filter(|f| !asking && p.draw.adding.is_none() && Self::opens_here(f)) {
                p.add_picture(f, ctx);
            }
        }
        if let Some(p) = &mut self.picture {
            p.holding = std::mem::take(&mut p.held);
            if !p.holding {
                p.settle();
            }
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(th.extreme)).show(ctx, |ui| {
            if let Some(p) = &mut self.picture {
                p.canvas(ui, &th);
            }
        });
        // One question at a time, and the other ones first.
        if !own {
            self.picture_question(ctx);
        }
    }

    /// Its question is up, or will be.
    pub(super) fn picture_asks(&self) -> bool {
        self.picture.as_ref().is_some_and(|p| p.asks())
    }

    fn picture_keys(&mut self, ctx: &egui::Context) {
        let Some(p) = &mut self.picture else { return };
        if p.leaving.is_some() || p.asks() {
            return;
        }
        // A box or a menu that's open has the keys, but for the size's own.
        let now = ctx.wants_keyboard_input() || ctx.memory(|m| m.any_popup_open());
        let before = std::mem::replace(&mut p.typing, now);
        let typing = now || before;
        let (m, keys) = ctx.input(|i| {
            let held = |k: &Key, repeat: &bool| *repeat && !matches!(k, Key::ArrowLeft | Key::ArrowRight | Key::Z | Key::Y);
            (i.modifiers, i.events.iter().filter_map(|e| match e {
                egui::Event::Key { key, pressed: true, repeat, .. } if !held(key, repeat) => Some(*key),
                _ => None,
            }).collect::<Vec<_>>())
        });
        for k in keys {
            let Some(p) = &mut self.picture else { return };
            match (k, m.command) {
                (Key::Escape, _) if p.crop.is_some() => p.crop = None,
                (Key::Escape, _) if p.size.is_some() => p.size = None,
                (Key::Escape, _) if typing => {}
                (Key::Escape, _) if p.draw.making.take().is_some() || p.draw.picked.take().is_some() => {}
                (Key::Escape, _) => {
                    // Or the question it brings up would take it as an answer.
                    ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
                    self.leave_picture(Leave::Close, ctx);
                }
                (Key::Enter, _) if p.crop.is_some() => self.finish_crop(),
                (Key::S, true) => self.save_picture(None, ctx),
                _ if typing || p.crop.is_some() || p.draft.is_some() || p.draw.making.is_some() => {}
                (Key::Delete | Key::Backspace, false) => {
                    p.remove_picked();
                }
                (Key::Z, true) if m.shift => {
                    p.history.redo();
                }
                (Key::Z, true) => {
                    p.history.undo();
                }
                (Key::Y, true) => {
                    p.history.redo();
                }
                (Key::ArrowLeft, false) => self.step_picture(-1, ctx),
                (Key::ArrowRight, false) => self.step_picture(1, ctx),
                _ => {}
            }
        }
    }

    fn finish_crop(&mut self) {
        let Some(p) = &mut self.picture else { return };
        if let Some(c) = p.crop.take() {
            p.change(|e| {
                let _ = e.crop(c);
            });
            (p.zoom, p.pan) = (None, egui::Vec2::ZERO);
        }
    }

    fn picture_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let th = self.theme;
        let Some(p) = &mut self.picture else { return };
        let ready = p.picture.is_some();
        let (at, n) = (p.others.iter().position(|o| *o == p.path), p.others.len());
        let whole = p.pixels();
        let (w, h) = p.history.now().size_of(whole);
        let mut step = 0;
        let (mut close, mut done_crop, mut save, mut usual) = (false, false, None, false);
        ui.horizontal_wrapped(|ui| {
            close = icons::button(ui, Icon::Close, 30.0, false, true, "Back to the files (Esc)").clicked();
            if icons::button(ui, Icon::Back, 30.0, false, at.is_some_and(|i| i > 0), "The one before (Left)").clicked() {
                step = -1;
            }
            if icons::button(ui, Icon::Forward, 30.0, false, at.is_some_and(|i| i + 1 < n), "The next one (Right)").clicked() {
                step = 1;
            }
            let name = p.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            ui.label(RichText::new(format!("{}{}", truncate(&name, 28), if p.changed() { " *" } else { "" })).color(th.text).strong()).on_hover_text(p.path.display().to_string());
            if ready {
                ui.label(RichText::new(format!("{w} × {h}")).color(th.text_weak));
            }
            if p.picture.as_ref().is_some_and(|p| p.0.moving) {
                ui.label(RichText::new("Moves: first frame only").color(th.warn)).on_hover_text("Other app plays it");
            }
            ui.separator();
            if p.crop.is_some() {
                let whole = p.showing().size_of(whole);
                for (label, shape) in [("Any shape", None), ("Square", Some(1.0)), ("4:3", Some(4.0 / 3.0)), ("3:2", Some(1.5)), ("16:9", Some(16.0 / 9.0)), ("9:16", Some(9.0 / 16.0))] {
                    if ui.selectable_label(p.shape == shape, label).clicked() {
                        p.shape = shape;
                        p.crop = p.crop.map(|c| fitted(c, shape.map(|s| s * whole.1 as f32 / whole.0.max(1) as f32), [false, false, true, true]));
                    }
                }
                done_crop = ui.add(egui::Button::new(RichText::new("Crop").color(Color32::WHITE)).fill(th.accent)).on_hover_text("Enter").clicked();
                if ui.button("Cancel").clicked() {
                    p.crop = None;
                }
                return;
            }
            usual = ui.button("Other app").on_hover_text("Open it in the program Windows uses for these").clicked();
            // Not a group of its own: that couldn't wrap to the whole width.
            if !ready {
                ui.disable();
            }
            {
                if ui.button("Crop").clicked() {
                    p.crop = Some(p.history.now().cropped());
                    (p.zoom, p.pan) = (None, egui::Vec2::ZERO);
                }
                if ui.button("⟲").on_hover_text("Turn left").clicked() {
                    p.change(Edit::turn_left);
                }
                if ui.button("⟳").on_hover_text("Turn right").clicked() {
                    p.change(Edit::turn_right);
                }
                ui.menu_button("Flip", |ui| {
                    if ui.button("Left and right").clicked() {
                        p.change(Edit::flip_across);
                        ui.close_menu();
                    }
                    if ui.button("Top and bottom").clicked() {
                        p.change(Edit::flip_down);
                        ui.close_menu();
                    }
                });
                let mut deg = p.draft.as_ref().unwrap_or(p.history.now()).straightened_by();
                ui.spacing_mut().slider_width = 80.0;
                // A slider doesn't wrap by itself: it would be cut off.
                if ui.available_size_before_wrap().x < 200.0 {
                    ui.end_row();
                }
                let r = ui.add(egui::Slider::new(&mut deg, -45.0..=45.0).suffix("°").fixed_decimals(1).text("Tilt")).on_hover_text("Straighten it. Click the number to type one.");
                if r.changed() {
                    let mut e = p.drafting(r.id);
                    e.straighten(deg);
                    p.draft = Some(e);
                }
                p.held |= r.dragged() || r.has_focus();
                if ui.add(egui::Button::new("Color").selected(p.color_open)).clicked() {
                    p.color_open = !p.color_open;
                    p.close_drawing();
                }
                if ui.add(egui::Button::new("Draw").selected(p.draw.open)).on_hover_text("Pen, shapes, text, pictures, black out").clicked() {
                    p.color_open = false;
                    if p.draw.open { p.close_drawing() } else { p.draw.open = true }
                }
                if p.size.is_none() {
                    if ui.button("Resize").clicked() {
                        p.size = Some((w.to_string(), h.to_string()));
                    }
                } else if let Some((tw, thigh)) = &mut p.size {
                    let a = ui.add(egui::TextEdit::singleline(tw).desired_width(54.0));
                    ui.label("×");
                    let b = ui.add(egui::TextEdit::singleline(thigh).desired_width(54.0));
                    // The other side follows, so nothing is stretched.
                    let side = |s: &str, from: u32, to: u32| s.trim().parse::<f64>().ok().map(|v| ((v * to as f64 / from.max(1) as f64).round().max(1.0) as u64).to_string());
                    if a.changed() {
                        *thigh = side(tw, w, h).unwrap_or_default();
                    } else if b.changed() {
                        *tw = side(thigh, h, w).unwrap_or_default();
                    }
                    let size = tw.trim().parse().ok().zip(thigh.trim().parse().ok());
                    let mut e = p.history.now().clone();
                    let fits = size.is_some() && e.resize(size).and_then(|_| e.fits(whole)).is_ok();
                    let enter = (a.lost_focus() || b.lost_focus()) && ui.input(|i| i.key_pressed(Key::Enter));
                    let hint = format!("Each side can be 1 to {} pixels, and 100 megapixels in all", picture::MAX_SIDE);
                    if ui.add_enabled(fits, egui::Button::new("Set")).on_disabled_hover_text(hint).clicked() || (enter && fits) {
                        p.history.change(e);
                        p.size = None;
                    }
                }
                ui.separator();
                if ui.add_enabled(p.history.can_undo(), egui::Button::new("Undo")).on_hover_text("Ctrl+Z").clicked() {
                    p.history.undo();
                    p.size = None;
                }
                if ui.add_enabled(p.history.can_redo(), egui::Button::new("Redo")).on_hover_text("Ctrl+Y").clicked() {
                    p.history.redo();
                    p.size = None;
                }
                ui.separator();
                let fit = p.zoom.is_none();
                if ui.selectable_label(fit, "Fit").clicked() {
                    (p.zoom, p.pan) = (None, egui::Vec2::ZERO);
                }
                if ui.selectable_label(p.zoom == Some(1.0), "100%").clicked() {
                    (p.zoom, p.pan) = (Some(1.0), egui::Vec2::ZERO);
                }
                ui.separator();
                if p.saving.is_some() {
                    ui.spinner();
                } else {
                    if ui.add_enabled(p.changed(), egui::Button::new("Save")).on_hover_text("Ctrl+S. The one before goes to the Recycle Bin. Date, camera and place stay in it.").clicked() {
                        save = Some(None);
                    }
                    ui.menu_button("Save a copy", |ui| {
                        for (label, f) in [("JPG, small", Format::Jpeg(92)), ("PNG, exact", Format::Png), ("WebP, exact", Format::WebP), ("BMP", Format::Bmp)] {
                            if ui.button(label).on_hover_text("Without date, camera and place, so they don't go along when you share it.").clicked() {
                                save = Some(Some(f));
                                ui.close_menu();
                            }
                        }
                    });
                }
            }
        });
        let path = p.path.clone();
        if close {
            self.leave_picture(Leave::Close, ctx);
        } else if step != 0 {
            self.step_picture(step, ctx);
        } else if done_crop {
            self.finish_crop();
        } else if let Some(copy) = save {
            self.save_picture(copy, ctx);
        } else if usual {
            if let Err(e) = shell::open(&path) {
                self.toast(format!("{e:#}"));
            }
        }
    }

    fn picture_question(&mut self, ctx: &egui::Context) {
        let th = self.theme;
        if let Some(p) = self.picture.as_mut().filter(|p| p.leaving.is_some()) {
            p.crop = None;
        }
        let Some(p) = self.picture.as_mut().filter(|p| p.asks()) else { return };
        if p.says_where.is_some() {
            if p.place_message(ctx, &th) {
                if let Some(how) = p.go_on() {
                    self.leave_picture(how, ctx);
                }
            }
            return;
        }
        let Some(how) = p.leaving.clone() else { return };
        let moving = p.picture.as_ref().is_some_and(|p| p.0.moving);
        let over = !moving && Format::of(&p.path).is_some();
        let (mut stay, mut drop, mut save) = (false, false, false);
        modal(ctx, &th, "picture-leave", |ui| {
            ui.heading("Save the changes?");
            ui.label(if over { "The picture from before goes to the Recycle Bin." } else { "They're saved as a PNG copy beside the original." });
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                save = ui.add(egui::Button::new(RichText::new(if over { "Save" } else { "Save a copy" }).color(Color32::WHITE)).fill(th.accent)).clicked();
                drop = ui.button("Don't save").clicked();
                // Not an Esc that's still held from leaving.
                let esc = ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { key: Key::Escape, pressed: true, repeat: false, .. })));
                stay = ui.button("Keep editing").clicked() || esc;
            });
        });
        if save {
            self.save_picture(if over { None } else { Some(Format::Png) }, ctx);
        } else if drop {
            self.left_picture(how, ctx);
        } else if stay {
            if how == Leave::Quit {
                crate::update::dont_restart();
            }
            if let Some(p) = &mut self.picture {
                p.leaving = None;
            }
        }
    }
}

/// What agents can do with the open picture (`app/agent.rs`).
impl App {
    pub(super) fn picture_state(&self) -> serde_json::Value {
        self.picture.as_ref().map_or(serde_json::Value::Null, PictureUi::state)
    }

    /// None: no picture is open and ready.
    pub(super) fn change_picture(&mut self, f: impl FnOnce(&mut Edit) -> anyhow::Result<()>) -> Option<anyhow::Result<()>> {
        let p = self.picture.as_mut().filter(|p| p.picture.is_some())?;
        let whole = p.pixels();
        let mut e = p.history.now().clone();
        let r = f(&mut e).and_then(|_| e.fits(whole));
        if r.is_ok() {
            p.history.change(e);
        }
        Some(r)
    }

    pub(super) fn draw_wanted(&mut self, w: drawing::Wanted) -> Option<Result<u64, &'static str>> {
        self.picture.as_mut().filter(|p| p.picture.is_some()).map(|p| p.draw_wanted(w))
    }

    /// False: no picture is open and ready.
    pub(super) fn add_picture_layer(&mut self, path: PathBuf, ctx: &egui::Context) -> bool {
        self.picture.as_mut().filter(|p| p.picture.is_some()).map(|p| p.add_picture(path, ctx)).is_some()
    }

    /// What Auto would do to the open picture.
    pub(super) fn picture_auto(&self) -> Option<Tone> {
        self.picture.as_ref().filter(|p| p.picture.is_some()).map(|p| p.auto(p.history.now()))
    }

    /// Back or forward in the picture's own history.
    pub(super) fn picture_history(&mut self, back: bool) -> Option<bool> {
        let p = self.picture.as_mut().filter(|p| p.picture.is_some())?;
        Some(if back { p.history.undo() } else { p.history.redo() })
    }

    /// The person is in the middle of something in the editor.
    pub(super) fn picture_busy(&self) -> bool {
        self.picture.as_ref().is_some_and(|p| p.busy())
    }

    pub(super) fn picture_unsaved(&self) -> bool {
        self.picture.as_ref().is_some_and(|p| p.unsaved() || p.saving.is_some())
    }

    pub(super) fn picture_path(&self) -> Option<&Path> {
        self.picture.as_ref().map(|p| p.path.as_path())
    }

    pub(super) fn save_picture_copy(&mut self, kind: &str, ctx: &egui::Context) -> Option<Result<(), String>> {
        self.picture.as_mut()?.save_agents_copy(kind, ctx)
    }

    pub(super) fn close_picture(&mut self, ctx: &egui::Context) -> bool {
        self.leave_picture(Leave::Close, ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crop_stays_inside_and_keeps_its_shape() {
        let near = |a: [f32; 4], b: [f32; 4]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4);
        // Free: only kept inside.
        assert!(near(fitted([-0.5, 0.2, 0.5, 2.0], None, [true, false, false, true]), [0.0, 0.2, 0.5, 1.0]));
        // From the right edge, square: the height follows the width.
        assert!(near(fitted([0.1, 0.1, 0.5, 0.9], Some(1.0), [false, false, true, false]), [0.1, 0.1, 0.5, 0.5]));
        // From the bottom only: the width follows.
        assert!(near(fitted([0.1, 0.1, 0.9, 0.4], Some(2.0), [false, false, false, true]), [0.1, 0.1, 0.7, 0.4]));
        // No room for it: smaller, same shape, the other corner stays.
        assert!(near(fitted([0.0, 0.5, 1.0, 0.6], Some(1.0), [false, false, true, true]), [0.0, 0.5, 0.5, 1.0]));
        assert!(near(fitted([0.0, 0.0, 0.9, 0.3], Some(1.0), [true, true, false, false]), [0.6, 0.0, 0.9, 0.3]));
        for c in [[0.5; 4], [1.0; 4], [0.0; 4]] {
            for m in [[true, true, false, false], [false, false, true, true]] {
                let [l, t, r, b] = fitted(c, None, m);
                assert!(l < r && t < b && l >= 0.0 && b <= 1.0, "{c:?}");
            }
        }
    }

    #[test]
    fn dragging_a_corner_crops_and_the_keys_of_the_mouse_stay_inside() {
        let d = std::env::temp_dir().join(format!("trees-picture-ui-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let path = d.join("a.png");
        image::RgbaImage::from_pixel(200, 100, image::Rgba([1, 2, 3, 255])).save(&path).unwrap();
        let ctx = egui::Context::default();
        let mut p = PictureUi::open(path, Vec::new(), &ctx);
        let th = Theme::dark();
        let frame = |p: &mut PictureUi, events: Vec<egui::Event>| {
            let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 300.0))), events, ..Default::default() };
            let _ = ctx.run(input, |ctx| {
                p.poll(ctx);
                egui::CentralPanel::default().frame(egui::Frame::new()).show(ctx, |ui| p.canvas(ui, &th));
            });
        };
        for _ in 0..500 {
            frame(&mut p, vec![]);
            if p.texture.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(p.texture.is_some(), "{:?}", p.error);
        p.crop = Some([0.0, 0.0, 1.0, 1.0]);
        // 200 × 100 in the middle of 400 × 300: from 100, 100 to 300, 200.
        let drag = |p: &mut PictureUi, from: (f32, f32), to: (f32, f32)| {
            let (a, b) = (egui::pos2(from.0, from.1), egui::pos2(to.0, to.1));
            let press = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
            frame(p, vec![egui::Event::PointerMoved(a)]);
            frame(p, vec![press(a, true)]);
            frame(p, vec![egui::Event::PointerMoved(a + (b - a) * 0.5)]);
            frame(p, vec![egui::Event::PointerMoved(b)]);
            frame(p, vec![press(b, false)]);
            frame(p, vec![]);
        };
        let near = |a: Option<[f32; 4]>, b: [f32; 4]| a.unwrap().iter().zip(b).all(|(x, y)| (x - y).abs() < 0.02);
        drag(&mut p, (300.0, 200.0), (200.0, 150.0));
        assert!(near(p.crop, [0.0, 0.0, 0.5, 0.5]), "{:?}", p.crop);
        // By the middle: all of it moves, and stops at the edge.
        drag(&mut p, (150.0, 125.0), (390.0, 125.0));
        assert!(near(p.crop, [0.5, 0.0, 1.0, 0.5]), "{:?}", p.crop);
        // Outside: a new one.
        drag(&mut p, (120.0, 180.0), (160.0, 195.0));
        assert!(near(p.crop, [0.1, 0.8, 0.3, 0.95]), "{:?}", p.crop);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn only_the_picture_itself_keeps_what_its_camera_wrote() {
        use image::ImageEncoder;
        let d = std::env::temp_dir().join(format!("trees-picture-camera-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (path, db) = (d.join("a.png"), d.join("none.db"));
        let mut e = image::codecs::png::PngEncoder::new(std::fs::File::create(&path).unwrap());
        e.set_exif_metadata(crate::camera::tests::from_a_phone(true)).unwrap();
        e.write_image(&[9; 20 * 10 * 3], 20, 10, image::ExtendedColorType::Rgb8).unwrap();
        let pic = picture::decode(&picture::read(&path).unwrap()).unwrap();
        for (copy, kept) in [(true, false), (false, true)] {
            let (at, told) = write(&pic, &Edit::default(), &path, Format::Png, copy, stamp(&path), &db).unwrap();
            assert_eq!(told.len(), !copy as usize, "the maker's notes: {told:?}");
            let now = std::fs::read(at).unwrap();
            assert_eq!(now.windows(19).any(|w| w == b"2026:07:04 18:30:00"), kept, "copy: {copy}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// From the file to the message: it's there when it should be, only then,
    /// and nothing closes the picture or the window before it was seen.
    #[test]
    fn a_place_left_in_a_blacked_out_picture_is_said_until_seen() {
        use image::ImageEncoder;
        let d = std::env::temp_dir().join(format!("trees-picture-place-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let (ctx, th) = (egui::Context::default(), Theme::named("", true));
        let time = std::cell::Cell::new(0.0);
        // What's written on screen, and whether it was closed.
        let shown = |p: &mut PictureUi, events: Vec<egui::Event>| {
            let (mut seen, mut text, mut button) = (false, String::new(), None);
            let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(900.0, 700.0))), time: Some(time.get()), events, ..Default::default() };
            time.set(time.get() + 0.05);
            let out = ctx.run(input, |ctx| seen = p.place_message(ctx, &th));
            for s in out.shapes {
                if let egui::Shape::Text(t) = s.shape {
                    text += t.galley.text();
                    text.push('\n');
                    if t.galley.text() == "Got it" {
                        button = Some(t.visual_bounding_rect().center());
                    }
                }
            }
            (seen, text, button)
        };
        for (name, place, hide, copy, said) in [("hidden", true, true, false, true), ("copy", true, true, true, false), ("plain", true, false, false, false), ("nowhere", false, true, false, false)] {
            let path = d.join(format!("{name}.png"));
            let mut e = image::codecs::png::PngEncoder::new(std::fs::File::create(&path).unwrap());
            if place {
                e.set_exif_metadata(crate::camera::tests::from_a_phone(true)).unwrap();
            }
            e.write_image(&[9; 20 * 10 * 3], 20, 10, image::ExtendedColorType::Rgb8).unwrap();
            let mut p = PictureUi::open(path, Vec::new(), &ctx);
            p.labels = d.join("none.db");
            for _ in 0..1000 {
                p.poll(&ctx);
                if p.picture.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            p.change(Edit::turn_right);
            if hide {
                p.add_layer(crate::layers::Layer::new(1, crate::layers::Kind::BlackOut { half: [0.1; 2] }, [0.5; 2], [0; 3])).unwrap();
            }
            p.save(copy.then_some(Format::Png), false, &ctx).unwrap();
            let s = p.saving.take().unwrap().recv().unwrap().unwrap();
            p.leaving = Some(Leave::Quit); // trees is being closed
            let told = p.was_saved(s);
            assert!(!told.iter().any(|t| t.contains("where it was taken")), "not among the small ones: {told:?}");
            if !said {
                assert_eq!(shown(&mut p, vec![]).1, "", "{name}");
                assert!(p.go_on() == Some(Leave::Quit), "{name}");
                continue;
            }
            assert!(p.asks() && p.holds() && p.busy() && p.go_on().is_none());
            // Also for a save that leads nowhere else.
            p.leaving = None;
            assert!(p.asks());
            p.leaving = Some(Leave::Quit);
            let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() };
            let (mut text, mut button) = (String::new(), None);
            for events in [vec![], vec![], vec![key(Key::Escape)], vec![key(Key::Enter)]] {
                let (seen, t, b) = shown(&mut p, events);
                time.set(time.get() + 3600.0); // it doesn't go by itself
                assert!(!seen && p.says_where.is_some());
                (text, button) = (t, b);
            }
            assert!(text.contains("still says where it was taken") && text.contains("hidden.png") && text.contains("Save a copy"), "{text}");
            let at = button.unwrap();
            let press = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
            shown(&mut p, vec![egui::Event::PointerMoved(at)]);
            shown(&mut p, vec![press(true)]);
            assert!(shown(&mut p, vec![press(false)]).0, "its button closes it");
            assert!(p.says_where.is_none() && !p.unsaved() && p.go_on() == Some(Leave::Quit));
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn saving_over_keeps_tags_and_notices_other_programs() {
        let d = std::env::temp_dir().join(format!("trees-picture-tags-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (path, db) = (d.join("a.png"), d.join("labels.db"));
        image::RgbaImage::from_pixel(20, 10, image::Rgba([1, 2, 3, 255])).save(&path).unwrap();
        let l = Labels::open_at(&db).unwrap();
        let tag = l.ensure_tag("trip").unwrap();
        let old = l.hash_for(&path).unwrap();
        l.set_tag(&old, tag, true).unwrap();
        l.set_favorite(&old, true).unwrap();
        let (pic, was) = (picture::decode(&picture::read(&path).unwrap()).unwrap(), stamp(&path));
        let mut e = Edit::default();
        e.turn_right();
        assert_eq!(write(&pic, &e, &path, Format::Png, false, was, &db).unwrap(), (path.clone(), vec![]));
        let new = l.hash_for(&path).unwrap();
        assert!(new != old && l.is_favorite(&new).unwrap());
        assert_eq!(l.tags_of(&new).unwrap().len(), 1);
        assert_eq!(picture::decode(&picture::read(&path).unwrap()).unwrap().pixels.dimensions(), (10, 20));
        // Changed by someone else since: refused, and left as they made it.
        std::fs::write(&path, "theirs").unwrap();
        assert!(write(&pic, &e, &path, Format::Png, false, was, &db).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"theirs");
        drop(l);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_agents_copy_leaves_the_picture_itself_alone() {
        let d = std::env::temp_dir().join(format!("trees-picture-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let path = d.join("a.png");
        image::RgbaImage::from_pixel(20, 10, image::Rgba([1, 2, 3, 255])).save(&path).unwrap();
        let (bytes, was) = (std::fs::read(&path).unwrap(), stamp(&path));
        let ctx = egui::Context::default();
        let mut p = PictureUi::open(path.clone(), Vec::new(), &ctx);
        for _ in 0..500 {
            p.poll(&ctx);
            if p.picture.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        for (i, kind) in ["png", "jpg", "webp", "bmp", "png"].into_iter().enumerate() {
            p.change(Edit::turn_right);
            p.save_agents_copy(kind, &ctx).unwrap().unwrap();
            let saved = p.saving.take().unwrap().recv().unwrap();
            assert!(std::fs::read(&path).is_ok_and(|b| b == bytes) && stamp(&path) == was, "{kind}: the original changed");
            let at = saved.unwrap().at;
            assert!(at != path && at.parent() == Some(&d), "{at:?}");
            assert_eq!(std::fs::read_dir(&d).unwrap().count(), i + 2);
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// All the way: from the file to the message and to what agents see.
    #[test]
    fn a_softer_save_is_said() {
        let d = std::env::temp_dir().join(format!("trees-picture-soft-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let ctx = egui::Context::default();
        for (wide, soft) in [(12_000, true), (1_200, false)] {
            let path = d.join(format!("{wide}.png"));
            image::RgbaImage::from_pixel(wide, 60, image::Rgba([255; 4])).save(&path).unwrap();
            let mut p = PictureUi::open(path, Vec::new(), &ctx);
            for _ in 0..1000 {
                p.poll(&ctx);
                if p.picture.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let text = crate::layers::Kind::Text { text: "W".into(), high: 0.5 };
            p.add_layer(crate::layers::Layer::new(1, text, [0.5, 0.0025], [0; 3])).unwrap();
            p.save_agents_copy("png", &ctx).unwrap().unwrap();
            let s = p.saving.take().unwrap().recv().unwrap().unwrap();
            let told = p.was_saved(s);
            assert_eq!(told.iter().any(|t| t.contains("softer")), soft, "{wide}: {told:?}");
            assert_eq!(p.state()["saved_text_is_softer"], soft, "{wide}");
            assert_eq!(told[0], format!("Saved a copy: {wide} (edited).png"));
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The file as it was is in the Recycle Bin, but only who reads this knows
    /// to look.
    #[test]
    fn what_didnt_come_along_is_said() {
        let d = std::env::temp_dir().join(format!("trees-picture-told-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let ctx = egui::Context::default();
        for (case, said) in [("tags", None), ("people", Some("have to be named again")), ("broken", Some("tags couldn't be moved")), ("camera", Some("camera details")), ("words", Some("caption, keywords or stars"))] {
            let in_file = match case {
                "camera" => &b"Exif\0\0not readable"[..],
                "words" => b"http://ns.adobe.com/xap/1.0/\0<x xmp:Rating=\"5\"/>",
                _ => b"",
            };
            let ext = if in_file.is_empty() { "png" } else { "jpg" };
            let (path, db) = (d.join(format!("{case}.{ext}")), d.join(format!("{case}.db")));
            image::RgbImage::from_pixel(20, 10, image::Rgb([1, 2, 3])).save(&path).unwrap();
            if !in_file.is_empty() {
                let mut b = std::fs::read(&path).unwrap();
                let len = (in_file.len() as u16 + 2).to_be_bytes();
                b.splice(2..2, [&[0xFF, 0xE1], &len[..], in_file].concat());
                std::fs::write(&path, b).unwrap();
            }
            if case == "broken" {
                std::fs::write(&db, "not a store ".repeat(500)).unwrap();
            } else {
                let l = Labels::open_at(&db).unwrap();
                let h = l.hash_for(&path).unwrap();
                l.set_tag(&h, l.ensure_tag("trip").unwrap(), true).unwrap();
                if case == "people" {
                    let c = rusqlite::Connection::open(&db).unwrap();
                    c.execute("INSERT INTO people (id,name,created,updated) VALUES (1,'Ann',0,0)", []).unwrap();
                    c.execute("INSERT INTO faces (h,x,y,w,hgt,person_id,source,updated) VALUES (?1,0,0,5,5,1,'t',0)", [&h]).unwrap();
                }
            }
            let mut p = PictureUi::open(path, Vec::new(), &ctx);
            p.labels = db;
            for _ in 0..1000 {
                p.poll(&ctx);
                if p.picture.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            p.change(Edit::turn_right);
            p.save(None, false, &ctx).unwrap();
            let s = p.saving.take().unwrap().recv().unwrap().unwrap();
            let told = p.was_saved(s);
            assert_eq!(told[0], format!("Saved {case}.{ext}. The one before is in the Recycle Bin."));
            assert_eq!(told.len(), 1 + said.iter().len(), "{told:?}");
            assert!(said.is_none_or(|t| told[1].contains(t)), "{case}: {told:?}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn what_is_in_a_copy_is_not_lost() {
        let mut p = PictureUi::open(PathBuf::from("none.png"), Vec::new(), &egui::Context::default());
        p.change(Edit::turn_left);
        assert!(p.changed() && p.unsaved());
        // The person's own copy has it, so closing loses nothing; Save still can.
        p.kept = Some(p.history.now().clone());
        assert!(p.changed() && !p.unsaved());
        p.change(Edit::turn_left);
        assert!(p.unsaved());
        p.history.undo();
        p.history.undo();
        assert!(!p.changed(), "all taken back: nothing to save");
        // A slider still held counts.
        let mut e = Edit::default();
        e.straighten(3.0);
        p.draft = Some(e);
        assert!(p.unsaved() && p.busy());
        p.settle();
        assert!(p.history.can_undo() && !p.busy());
        p.crop = Some([0.0, 0.0, 0.5, 0.5]);
        assert!(p.save(None, false, &egui::Context::default()).is_err());
    }
}
