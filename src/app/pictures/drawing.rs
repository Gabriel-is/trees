//! Drawing on the open picture: the tools, the list of layers, and taking a
//! layer with the mouse. What's drawn is a `Layer` in the picture's changes.

use super::*;
use crate::layers::{Blend, Kind, Layer, Shared, BLENDS};

/// More than anyone draws by hand, and a limit for agents.
const MOST_LAYERS: usize = 300;
/// Pictures on top keep their pixels in memory.
const MOST_PICTURES: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Tool {
    Select,
    Pen,
    Arrow,
    Box,
    Oval,
    Text,
    BlackOut,
}

const TOOLS: [(Tool, &str, &str); 7] = [
    (Tool::Select, "Select", "Click a layer to take it, drag to move it"),
    (Tool::Pen, "Pen", "Draw by hand"),
    (Tool::Arrow, "Arrow", "Drag to where it points"),
    (Tool::Box, "Box", "Shift: a square"),
    (Tool::Oval, "Oval", "Shift: a circle"),
    (Tool::Text, "Text", "Click where it goes"),
    (Tool::BlackOut, "Black out", "Wipes what's under it: in the saved picture nothing is left there"),
];

/// How new things look.
#[derive(Clone, Copy, Debug)]
pub(in crate::app) struct Style {
    pub color: [u8; 3],
    /// 1 to 100.
    pub thick: f32,
    pub filled: bool,
    pub text: f32,
}

impl Default for Style {
    fn default() -> Self {
        Style { color: [230, 40, 40], thick: 6.0, filled: false, text: 12.0 }
    }
}

/// Sliders go from 1 to 100; lengths are parts of the longest side.
const THICK: f32 = 0.001;
const HIGH: f32 = 0.005;

#[derive(Clone, Copy, PartialEq)]
enum Grab {
    Move,
    Scale,
    Turn,
}

struct Hold {
    how: Grab,
    from: Arc<Layer>,
    /// Where the mouse took it, on the picture.
    at: [f32; 2],
}

pub(super) struct Draw {
    pub open: bool,
    tool: Tool,
    style: Style,
    pub picked: Option<u64>,
    /// The line or shape being drawn, as points on the picture.
    pub making: Option<Vec<[f32; 2]>>,
    hold: Option<Hold>,
    /// Just finished, and not in the drawn picture yet.
    ink: Option<Arc<Layer>>,
    pub adding: Option<Receiver<Result<Arc<image::RgbaImage>, String>>>,
}

impl Default for Draw {
    fn default() -> Self {
        Draw { open: false, tool: Tool::Pen, style: Style::default(), picked: None, making: None, hold: None, ink: None, adding: None }
    }
}

/// Between the screen and the picture as it was opened.
pub(super) struct View {
    pub rect: egui::Rect,
    pub edit: Edit,
    pub whole: (u32, u32),
}

impl View {
    fn on_picture(&self, q: egui::Pos2) -> [f32; 2] {
        self.edit.to_source(self.whole, [(q.x - self.rect.min.x) / self.rect.width(), (q.y - self.rect.min.y) / self.rect.height()])
    }

    fn on_screen(&self, p: [f32; 2]) -> egui::Pos2 {
        let [x, y] = self.edit.to_shown(self.whole, p);
        self.rect.min + vec2(x * self.rect.width(), y * self.rect.height())
    }

    /// Points on the screen for a length on the picture.
    fn points(&self) -> f32 {
        self.on_screen([0.0, 0.0]).distance(self.on_screen([1.0, 0.0])).max(1e-3)
    }
}

fn next_id() -> u64 {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    LAST.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// What the tool makes of these points on the picture. Upright as the picture
/// is now, however it was turned.
pub(in crate::app) fn made(tool: Tool, points: &[[f32; 2]], text: &str, edit: &Edit, s: &Style) -> Option<Layer> {
    let (first, last) = (*points.first()?, *points.last()?);
    let (mut lo, mut hi) = (first, first);
    for p in points {
        for i in 0..2 {
            (lo[i], hi[i]) = (lo[i].min(p[i]), hi[i].max(p[i]));
        }
    }
    let mut l = Layer::new(next_id(), Kind::BlackOut { half: [0.0; 2] }, [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0], s.color);
    (l.place.degrees, l.place.mirrored) = edit.upright();
    let (a, b) = (l.place.to_layer(first), l.place.to_layer(last));
    let half = [(b[0] - a[0]).abs() / 2.0, (b[1] - a[1]).abs() / 2.0];
    let wide = s.thick * THICK;
    let line = (!s.filled).then_some(wide);
    l.kind = match tool {
        Tool::Select => return None,
        Tool::Pen => Kind::Pen { points: Arc::new(points.iter().map(|p| l.place.to_layer(*p)).collect()), wide },
        Tool::Arrow => Kind::Arrow { from: a, to: b, wide },
        Tool::Box => Kind::Box { half, line },
        Tool::Oval => Kind::Oval { half, line },
        Tool::Text => Kind::Text { text: text.into(), high: s.text * HIGH },
        Tool::BlackOut => Kind::BlackOut { half },
    };
    let something = match tool {
        Tool::Pen | Tool::Text => true,
        Tool::Arrow => half[0].hypot(half[1]) > 0.001,
        _ => half[0] > 0.0005 && half[1] > 0.0005,
    };
    something.then_some(l)
}

fn name(l: &Layer) -> String {
    match &l.kind {
        Kind::Pen { .. } => "Pen".into(),
        Kind::Arrow { .. } => "Arrow".into(),
        Kind::Box { .. } => "Box".into(),
        Kind::Oval { .. } => "Oval".into(),
        Kind::Text { text, .. } => {
            let t = text.trim().lines().next().unwrap_or_default();
            if t.is_empty() { "Text".into() } else { truncate(t, 16) }
        }
        Kind::Picture { .. } => "Picture".into(),
        Kind::BlackOut { .. } => "Black out".into(),
    }
}

/// Drawn by the window, until the picture itself has it.
fn paint(painter: &egui::Painter, l: &Layer, v: &View) {
    let at = |p: [f32; 2]| v.on_screen(l.place.to_picture(p));
    let px = v.points() * l.place.scale;
    let color = Color32::from_rgb(l.color[0], l.color[1], l.color[2]);
    let line = |a: egui::Pos2, b: egui::Pos2, w: f32| {
        painter.line_segment([a, b], egui::Stroke::new(w, color));
        painter.circle_filled(a, w / 2.0, color);
        painter.circle_filled(b, w / 2.0, color);
    };
    let round = |points: Vec<egui::Pos2>, wide: Option<f32>| {
        painter.add(match wide {
            Some(w) => egui::Shape::closed_line(points, egui::Stroke::new(w * px, color)),
            None => egui::Shape::convex_polygon(points, color, egui::Stroke::NONE),
        });
    };
    let corners = |h: [f32; 2]| [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0], [-1.0, 1.0]].map(|[x, y]| at([x * h[0], y * h[1]])).to_vec();
    match &l.kind {
        Kind::Pen { points, wide } => {
            points.windows(2).for_each(|s| line(at(s[0]), at(s[1]), wide * px));
            if let [one] = points[..] {
                painter.circle_filled(at(one), wide * px / 2.0, color);
            }
        }
        Kind::Arrow { from, to, wide } => crate::layers::lines_of_arrow(*from, *to, *wide).iter().for_each(|[a, b]| line(at(*a), at(*b), wide * px)),
        Kind::Box { half, line } => round(corners(*half), *line),
        Kind::Oval { half, line } => round((0..64).map(|i| (i as f32 / 64.0 * std::f32::consts::TAU).sin_cos()).map(|(s, c)| at([c * half[0], s * half[1]])).collect(), *line),
        Kind::BlackOut { half } => {
            painter.add(egui::Shape::convex_polygon(corners(*half), Color32::BLACK, egui::Stroke::NONE));
        }
        Kind::Text { .. } | Kind::Picture { .. } => {}
    }
}

impl PictureUi {
    fn now(&self) -> &Edit {
        self.draft.as_ref().unwrap_or(self.history.now())
    }

    fn picked(&self) -> Option<Arc<Layer>> {
        self.now().layers.iter().find(|l| Some(l.id) == self.draw.picked).cloned()
    }

    pub(in crate::app) fn add_layer(&mut self, l: Layer) -> Result<u64, &'static str> {
        self.settle();
        let there = &self.history.now().layers;
        if there.len() >= MOST_LAYERS {
            return Err("That's as many layers as a picture can have.");
        }
        let pictures = there.iter().filter(|l| matches!(l.kind, Kind::Picture { .. })).count();
        if matches!(l.kind, Kind::Picture { .. }) && pictures >= MOST_PICTURES {
            return Err("That's as many pictures as can be put on one.");
        }
        let (id, l) = (l.id, Arc::new(l));
        self.change(|e| e.layers.push(l.clone()));
        self.draw.ink = Some(l);
        Ok(id)
    }

    /// Changes one layer, as a slider does.
    fn shift(&mut self, by: egui::Id, id: u64, f: impl FnOnce(&mut Layer)) {
        let mut e = self.drafting(by);
        e.layer(id, f);
        self.draft = Some(e);
    }

    pub(super) fn close_drawing(&mut self) {
        (self.draw.open, self.draw.picked, self.draw.making, self.draw.hold) = (false, None, None, None);
    }

    /// True if there was one to take away.
    pub(super) fn remove_picked(&mut self) -> bool {
        let Some(l) = self.picked().filter(|_| self.draw.open) else { return false };
        self.settle();
        self.change(|e| e.layers.retain(|o| o.id != l.id));
        self.draw.picked = None;
        true
    }

    /// Reads a picture to put on top of this one.
    pub(in crate::app) fn add_picture(&mut self, path: PathBuf, ctx: &egui::Context) {
        let (tx, rx) = channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            let r = picture::read(&path).and_then(|b| picture::decode(&b)).map(|o| no_bigger(&o.pixels, SHOWN_SIDE));
            let _ = tx.send(r.map_err(|e| format!("{e:#}")));
            c.request_repaint();
        });
        self.draw.adding = Some(rx);
    }

    /// Something to tell the person, if it didn't work.
    pub(super) fn poll_drawing(&mut self) -> Option<String> {
        let r = answer(&mut self.draw.adding, || Some(Err("it couldn't be read".into())))?;
        let pixels = match r {
            Ok(p) => p,
            Err(e) => return Some(format!("Couldn't add that picture: {e}")),
        };
        let (edit, whole) = (self.history.now().clone(), self.pixels());
        let [a, b, c] = [[0.5, 0.5], [0.25, 0.5], [0.5, 0.25]].map(|p| edit.to_source(whole, p));
        // Half of what shows, in the direction there's less room.
        let (w, h) = ((a[0] - b[0]).hypot(a[1] - b[1]) * 2.0, (a[0] - c[0]).hypot(a[1] - c[1]) * 2.0);
        let wide = w.min(h * pixels.width() as f32 / pixels.height().max(1) as f32);
        let mut l = Layer::new(next_id(), Kind::Picture { pixels: Shared(pixels), wide }, a, [0; 3]);
        (l.place.degrees, l.place.mirrored) = edit.upright();
        match self.add_layer(l) {
            Ok(id) => {
                (self.draw.picked, self.draw.tool) = (Some(id), Tool::Select);
                None
            }
            Err(e) => Some(e.into()),
        }
    }

    /// Whether the mouse draws or moves something, and not the whole picture.
    pub(super) fn draws(&self, resp: &egui::Response) -> bool {
        let by_hand = resp.dragged_by(egui::PointerButton::Primary);
        self.draw.open && by_hand && (self.draw.tool != Tool::Select || self.draw.hold.is_some() || resp.drag_started())
    }

    pub(super) fn draw_on(&mut self, ui: &egui::Ui, resp: &egui::Response, painter: &egui::Painter, v: &View, th: &Theme) {
        let primary = egui::PointerButton::Primary;
        let shows = self.texture.as_ref().is_some_and(|t| t.0 .0 == self.showing());
        if let Some(l) = self.draw.ink.clone() {
            if shows || !self.now().layers.iter().any(|o| o.id == l.id) {
                self.draw.ink = None;
            } else {
                paint(painter, &l, v);
            }
        }
        if !self.draw.open {
            return;
        }
        let (press, shift) = ui.input(|i| (i.pointer.press_origin(), i.modifiers.shift));
        let mouse = resp.interact_pointer_pos();
        if self.draw.tool == Tool::Select {
            self.take(ui, resp, painter, v, th);
            return;
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(if self.draw.tool == Tool::Text { egui::CursorIcon::Text } else { egui::CursorIcon::Crosshair });
        }
        if let (true, Some(q)) = (resp.clicked() && matches!(self.draw.tool, Tool::Text | Tool::Pen), mouse) {
            let text = self.draw.tool == Tool::Text;
            if let Some(l) = made(self.draw.tool, &[v.on_picture(q)], "Text", self.history.now(), &self.draw.style) {
                if let (Ok(id), true) = (self.add_layer(l), text) {
                    (self.draw.picked, self.draw.tool) = (Some(id), Tool::Select);
                }
            }
        }
        if self.draw.tool == Tool::Text {
            return;
        }
        if let (true, Some(q)) = (resp.drag_started_by(primary), press) {
            self.settle();
            self.draw.picked = None;
            self.draw.making = Some(vec![v.on_picture(q)]);
        }
        let Some(mut points) = self.draw.making.take() else { return };
        if let (true, Some(q)) = (resp.dragged_by(primary) || resp.drag_stopped_by(primary), mouse) {
            if self.draw.tool == Tool::Pen {
                // Closer than this makes no difference to see.
                if points.last().is_none_or(|l| v.on_screen(*l).distance(q) > 1.5) {
                    points.push(v.on_picture(q));
                }
            } else {
                points.truncate(1);
                let from = v.on_screen(points[0]);
                let mut by = q - from;
                if shift && self.draw.tool == Tool::Arrow {
                    let step = std::f32::consts::FRAC_PI_4;
                    by = egui::Vec2::angled((by.angle() / step).round() * step) * by.length();
                } else if shift {
                    let side = by.x.abs().max(by.y.abs());
                    by = vec2(side.copysign(by.x), side.copysign(by.y));
                }
                points.push(v.on_picture(from + by));
            }
        }
        let l = made(self.draw.tool, &points, "", self.history.now(), &self.draw.style);
        if let Some(l) = &l {
            paint(painter, l, v);
        }
        if resp.dragged_by(primary) {
            self.draw.making = Some(points);
        } else if let Some(l) = l {
            let pen = self.draw.tool == Tool::Pen;
            self.draw.picked = self.add_layer(l).ok().filter(|_| !pen);
        }
    }

    /// The Select tool.
    fn take(&mut self, ui: &egui::Ui, resp: &egui::Response, painter: &egui::Painter, v: &View, th: &Theme) {
        let primary = egui::PointerButton::Primary;
        let corners = |l: &Layer| {
            let h = l.half();
            [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0], [-1.0, 1.0]].map(|[x, y]| v.on_screen(l.place.to_picture([x * h[0], y * h[1]])))
        };
        let knob = |c: &[egui::Pos2; 4]| {
            let (top, middle) = (c[0] + (c[1] - c[0]) / 2.0, c[0] + (c[2] - c[0]) / 2.0);
            let up = (top - middle).normalized();
            top + if up == egui::Vec2::ZERO { vec2(0.0, -24.0) } else { up * 24.0 }
        };
        let what = |s: &Self, q: egui::Pos2| -> Option<(Grab, Arc<Layer>)> {
            if let Some(l) = s.picked() {
                let c = corners(&l);
                if knob(&c).distance(q) < GRIP {
                    return Some((Grab::Turn, l));
                }
                if c.iter().any(|c| c.distance(q) < GRIP) {
                    return Some((Grab::Scale, l));
                }
            }
            let (p, near) = (v.on_picture(q), 5.0 / v.points());
            s.now().layers.iter().rev().find(|l| !l.hidden && l.hit(p, near)).map(|l| (Grab::Move, l.clone()))
        };
        if let (true, Some(q)) = (resp.clicked(), resp.interact_pointer_pos()) {
            self.draw.picked = what(self, q).map(|(_, l)| l.id);
        }
        if let (true, Some(q)) = (resp.drag_started_by(primary), ui.input(|i| i.pointer.press_origin())) {
            self.settle();
            self.draw.hold = what(self, q).map(|(how, from)| Hold { how, from, at: v.on_picture(q) });
            self.draw.picked = self.draw.hold.as_ref().map(|h| h.from.id).or(self.draw.picked);
        }
        if !resp.dragged_by(primary) {
            self.draw.hold = None;
        }
        if let (Some(h), Some(q)) = (&self.draw.hold, resp.interact_pointer_pos()) {
            let (p, mid, mut to) = (v.on_picture(q), h.from.place.at, h.from.place);
            let from_mid = |p: [f32; 2]| vec2(p[0] - mid[0], p[1] - mid[1]);
            match h.how {
                Grab::Move => to.at = [mid[0] + p[0] - h.at[0], mid[1] + p[1] - h.at[1]],
                Grab::Scale => to.scale = (to.scale * from_mid(p).length() / from_mid(h.at).length().max(1e-4)).clamp(0.02, 50.0),
                Grab::Turn => {
                    to.degrees += (from_mid(p).angle() - from_mid(h.at).angle()).to_degrees();
                    if ui.input(|i| i.modifiers.shift) {
                        let (up, _) = self.history.now().upright();
                        to.degrees = ((to.degrees - up) / 15.0).round() * 15.0 + up;
                    }
                    to.degrees = (to.degrees + 180.0).rem_euclid(360.0) - 180.0;
                }
            }
            let id = h.from.id;
            self.shift(egui::Id::new(("layer", id)), id, |l| l.place = to);
            self.held = true;
        }
        if let Some(l) = self.picked() {
            let c = corners(&l);
            let line = egui::Stroke::new(1.5_f32, th.accent);
            painter.add(egui::Shape::closed_line(c.to_vec(), line));
            let k = knob(&c);
            painter.line_segment([c[0] + (c[1] - c[0]) / 2.0, k], line);
            for q in c.iter().chain([&k]) {
                painter.circle(*q, 5.0, Color32::WHITE, line);
            }
        }
        let over = self.draw.hold.as_ref().map(|h| h.how).or_else(|| resp.hover_pos().and_then(|q| what(self, q)).map(|w| w.0));
        if let Some(how) = over {
            ui.ctx().set_cursor_icon(match how {
                Grab::Move => egui::CursorIcon::Move,
                Grab::Scale => egui::CursorIcon::ResizeNwSe,
                Grab::Turn => egui::CursorIcon::Alias,
            });
        }
    }

    pub(super) fn draw_panel(&mut self, ui: &mut egui::Ui, th: &Theme) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (t, label, tip) in TOOLS {
                    if ui.add(egui::Button::new(label).selected(self.draw.tool == t)).on_hover_text(tip).clicked() {
                        self.draw.tool = t;
                        if t != Tool::Select {
                            self.draw.picked = None;
                        }
                    }
                }
                // Its name would be cut in two: a menu doesn't wrap by itself.
                if ui.available_size_before_wrap().x < 70.0 {
                    ui.end_row();
                }
                let (others, here) = (self.others.clone(), self.path.clone());
                let mut add = None;
                ui.add_enabled_ui(self.draw.adding.is_none(), |ui| {
                    ui.menu_button("Picture", |ui| {
                        ui.label(RichText::new("From this folder. You can also drop one here.").color(th.text_weak));
                        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                            for p in others.iter().filter(|p| **p != here).take(300) {
                                let n = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                if ui.button(truncate(&n, 34)).clicked() {
                                    add = Some(p.clone());
                                    ui.close_menu();
                                }
                            }
                        });
                    });
                });
                if let Some(p) = add {
                    self.add_picture(p, ui.ctx());
                }
            });
            ui.add_space(8.0);
            self.look(ui, th);
            ui.add_space(8.0);
            ui.separator();
            self.list(ui, th);
        });
    }

    /// Color, thickness and so on: of the layer that's picked, and of what
    /// comes next.
    fn look(&mut self, ui: &mut egui::Ui, th: &Theme) {
        ui.spacing_mut().slider_width = (ui.available_width() - 62.0).max(60.0);
        let one = self.picked();
        let kind = one.as_ref().map(|l| l.kind.clone());
        let t = self.draw.tool;
        let is = |f: fn(&Kind) -> bool, tools: &[Tool]| kind.as_ref().map_or(tools.contains(&t), f);
        let slide = |ui: &mut egui::Ui, held: &mut bool, label: &str, v: &mut f32, least: f32| {
            ui.label(RichText::new(label).color(th.text_weak));
            let r = ui.add(egui::Slider::new(v, least..=100.0).fixed_decimals(0).step_by(1.0));
            *held |= r.dragged() || r.has_focus();
            r
        };
        if let (Some(l), Some(Kind::Text { text, .. })) = (&one, &kind) {
            let mut text = text.clone();
            let r = ui.add(egui::TextEdit::multiline(&mut text).desired_rows(2).desired_width(f32::INFINITY).char_limit(2000));
            self.held |= r.has_focus();
            if r.changed() {
                self.shift(r.id, l.id, |l| if let Kind::Text { text: t, .. } = &mut l.kind { *t = text });
            }
        }
        if is(|k| !matches!(k, Kind::Picture { .. } | Kind::BlackOut { .. }), &[Tool::Pen, Tool::Arrow, Tool::Box, Tool::Oval, Tool::Text]) {
            let mut c = one.as_ref().map_or(self.draw.style.color, |l| l.color);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Color").color(th.text_weak));
                let r = ui.color_edit_button_srgb(&mut c);
                if r.changed() {
                    self.draw.style.color = c;
                    if let Some(l) = &one {
                        self.shift(r.id, l.id, |l| l.color = c);
                    }
                }
                // One step to undo, for as long as the mouse is down in it.
                self.held |= self.drafted == Some(r.id) && (r.changed() || ui.input(|i| i.pointer.any_down()));
                if is(|k| matches!(k, Kind::Box { .. } | Kind::Oval { .. }), &[Tool::Box, Tool::Oval]) {
                    let mut filled = match &kind {
                        Some(Kind::Box { line, .. } | Kind::Oval { line, .. }) => line.is_none(),
                        _ => self.draw.style.filled,
                    };
                    if crate::theme::tick_box(ui, &mut filled, "Filled").changed() {
                        self.draw.style.filled = filled;
                        let wide = self.draw.style.thick * THICK;
                        if let Some(l) = &one {
                            self.settle();
                            self.change(|e| e.layer(l.id, |l| if let Kind::Box { line, .. } | Kind::Oval { line, .. } = &mut l.kind { *line = (!filled).then_some(wide) }));
                        }
                    }
                }
            });
        }
        let wide = match &kind {
            Some(Kind::Pen { wide, .. } | Kind::Arrow { wide, .. }) => Some(wide / THICK),
            Some(Kind::Box { line, .. } | Kind::Oval { line, .. }) => line.map(|l| l / THICK),
            Some(_) => None,
            None => (matches!(t, Tool::Pen | Tool::Arrow) || (matches!(t, Tool::Box | Tool::Oval) && !self.draw.style.filled)).then_some(self.draw.style.thick),
        };
        if let Some(mut v) = wide {
            let r = slide(ui, &mut self.held, "Thickness", &mut v, 1.0);
            if r.changed() {
                self.draw.style.thick = v;
                if let Some(l) = &one {
                    self.shift(r.id, l.id, |l| match &mut l.kind {
                        Kind::Pen { wide, .. } | Kind::Arrow { wide, .. } | Kind::Box { line: Some(wide), .. } | Kind::Oval { line: Some(wide), .. } => *wide = v * THICK,
                        _ => {}
                    });
                }
            }
        }
        if is(|k| matches!(k, Kind::Text { .. }), &[Tool::Text]) {
            let mut v = match &kind {
                Some(Kind::Text { high, .. }) => high / HIGH,
                _ => self.draw.style.text,
            };
            let r = slide(ui, &mut self.held, "Text size", &mut v, 1.0);
            if r.changed() {
                self.draw.style.text = v;
                if let Some(l) = &one {
                    self.shift(r.id, l.id, |l| if let Kind::Text { high, .. } = &mut l.kind { *high = v * HIGH });
                }
            }
        }
        let Some(l) = one.filter(|l| !matches!(l.kind, Kind::BlackOut { .. })) else { return };
        let mut v = l.opacity;
        let r = slide(ui, &mut self.held, "Opacity", &mut v, 0.0);
        if r.changed() {
            self.shift(r.id, l.id, |l| l.opacity = v);
        }
        let mut blend = l.blend;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Blend").color(th.text_weak));
            egui::ComboBox::from_id_salt("layer-blend").selected_text(blend.label()).show_ui(ui, |ui| {
                BLENDS.iter().for_each(|b| {
                    ui.selectable_value(&mut blend, *b, b.label());
                });
            });
        });
        if blend != l.blend {
            self.settle();
            self.change(|e| e.layer(l.id, |l| l.blend = blend));
        }
    }

    fn list(&mut self, ui: &mut egui::Ui, th: &Theme) {
        let layers = self.now().layers.clone();
        ui.label(RichText::new(if layers.is_empty() { "No layers yet" } else { "Layers, the top one first" }).color(th.text_weak));
        let mut act: Option<(u64, &str)> = None;
        for (i, l) in layers.iter().enumerate().rev() {
            ui.push_id(l.id, |ui| ui.horizontal(|ui| {
                let mut on = !l.hidden;
                if crate::theme::tick_box(ui, &mut on, "").on_hover_text("Show it").changed() {
                    act = Some((l.id, if on { "show" } else { "hide" }));
                }
                let room = (ui.available_width() - 96.0).max(40.0);
                let b = egui::Button::new(name(l)).selected(self.draw.picked == Some(l.id)).truncate();
                if ui.add_sized([room, 24.0], b).clicked() {
                    (self.draw.picked, self.draw.tool) = (Some(l.id), Tool::Select);
                }
                if ui.add_enabled(i + 1 < layers.len(), egui::Button::new("↑")).on_hover_text("Up").clicked() {
                    act = Some((l.id, "up"));
                }
                if ui.add_enabled(i > 0, egui::Button::new("↓")).on_hover_text("Down").clicked() {
                    act = Some((l.id, "down"));
                }
                if ui.button("×").on_hover_text("Remove (Delete)").clicked() {
                    act = Some((l.id, "remove"));
                }
            }));
        }
        if let Some((id, what)) = act {
            self.settle();
            self.change(|e| {
                arrange(e, id, what);
            });
        }
    }
}

/// False if there is no such layer.
pub(in crate::app) fn arrange(e: &mut Edit, id: u64, what: &str) -> bool {
    let Some(i) = e.layers.iter().position(|l| l.id == id) else { return false };
    match what {
        "show" => e.layer(id, |l| l.hidden = false),
        "hide" => e.layer(id, |l| l.hidden = true),
        "up" if i + 1 < e.layers.len() => e.layers.swap(i, i + 1),
        "down" if i > 0 => e.layers.swap(i, i - 1),
        "remove" => drop(e.layers.remove(i)),
        _ => {}
    }
    true
}

/// For agents.
pub(super) fn listed(e: &Edit) -> serde_json::Value {
    e.layers.iter().map(|l| serde_json::json!({ "id": l.id, "name": name(l), "hidden": l.hidden, "opacity": l.opacity, "blend": l.blend.label() })).collect()
}

/// From an agent: the corners are parts of the picture as it shows now.
pub(in crate::app) struct Wanted<'a> {
    pub tool: Tool,
    pub from: [f32; 2],
    pub to: [f32; 2],
    pub text: &'a str,
    pub style: Style,
    pub opacity: f32,
    pub blend: Blend,
}

impl PictureUi {
    pub(super) fn draw_wanted(&mut self, w: Wanted) -> Result<u64, &'static str> {
        let (edit, whole) = (self.history.now().clone(), self.pixels());
        let ends = [w.from, w.to].map(|p| edit.to_source(whole, p));
        let mut l = made(w.tool, &ends, w.text, &edit, &w.style).ok_or("It's too small to see.")?;
        if let Kind::Text { text, high } = &mut l.kind {
            // As high as the box it was given.
            let [a, b] = ends.map(|p| l.place.to_layer(p));
            *high = ((b[1] - a[1]).abs() / text.split('\n').count() as f32).max(0.001);
        }
        (l.opacity, l.blend) = (w.opacity, w.blend);
        self.add_layer(l)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_drawn_is_upright_and_where_it_was_drawn() {
        let whole = (400, 300);
        let mut edits = vec![Edit::default()];
        for turn in 0..4 {
            for flip in [false, true] {
                let mut e = Edit::default();
                if flip {
                    e.flip_across();
                }
                (0..turn).for_each(|_| e.turn_right());
                e.straighten(12.0);
                e.crop([0.1, 0.2, 0.9, 0.7]).unwrap();
                edits.push(e);
            }
        }
        for e in edits {
            let ends = [[0.3, 0.3], [0.6, 0.5]].map(|p| e.to_source(whole, p));
            let style = Style { filled: true, ..Style::default() };
            let mut with = e.clone();
            with.layers.push(Arc::new(made(Tool::Box, &ends, "", &e, &style).unwrap()));
            let white = image::RgbaImage::from_pixel(whole.0, whole.1, image::Rgba([255; 4]));
            let img = with.apply(&white);
            let (w, h) = (img.width() as f32, img.height() as f32);
            for (x, y, there) in [(0.45, 0.4, true), (0.33, 0.33, true), (0.57, 0.47, true), (0.57, 0.33, true), (0.26, 0.4, false), (0.64, 0.4, false), (0.45, 0.25, false), (0.45, 0.56, false)] {
                let p = img.get_pixel((x * w) as u32, (y * h) as u32);
                assert_eq!(p[1] < 128, there, "{e:?} at {x} {y}: {p:?}");
            }
        }
    }

    /// A window of 800 by 600 with only the canvas, and a mouse.
    struct Hand {
        ctx: egui::Context,
        p: PictureUi,
        time: f64,
    }

    impl Hand {
        fn new() -> Self {
            let ctx = egui::Context::default();
            let mut p = PictureUi::open("x".into(), vec![], &ctx);
            p.opening = None;
            let img = Arc::new(image::RgbaImage::from_pixel(600, 400, image::Rgba([255; 4])));
            let mut png = std::io::Cursor::new(Vec::new());
            img.write_to(&mut png, image::ImageFormat::Png).unwrap();
            p.picture = Some((picture::decode(png.get_ref()).unwrap(), img.clone(), img));
            let mut h = Hand { ctx, p, time: 0.0 };
            for _ in 0..200 {
                h.frame(vec![]);
                if h.p.texture.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(h.p.texture.is_some());
            h
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            self.time += 0.1;
            let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(800.0, 600.0))), time: Some(self.time), events, ..Default::default() };
            let (p, th) = (&mut self.p, crate::theme::Theme::dark());
            let _ = self.ctx.run(input, |ctx| {
                p.poll(ctx);
                p.holding = std::mem::take(&mut p.held);
                if !p.holding {
                    p.settle();
                }
                egui::CentralPanel::default().frame(egui::Frame::new()).show(ctx, |ui| p.canvas(ui, &th));
            });
        }

        fn button(&mut self, (x, y): (f32, f32), pressed: bool) {
            self.frame(vec![egui::Event::PointerButton { pos: egui::pos2(x, y), button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }]);
        }

        fn drag(&mut self, from: (f32, f32), to: (f32, f32)) {
            self.frame(vec![egui::Event::PointerMoved(from.into())]);
            self.button(from, true);
            for i in 1..=10 {
                let t = i as f32 / 10.0;
                self.frame(vec![egui::Event::PointerMoved(egui::pos2(from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t))]);
            }
            self.button(to, false);
            self.frame(vec![]);
            self.frame(vec![]);
        }
    }

    /// The picture is 600 by 400, so it lies from 100, 100 to 700, 500.
    #[test]
    fn a_hand_crops_draws_moves_and_turns() {
        let mut h = Hand::new();
        h.p.crop = Some([0.0, 0.0, 1.0, 1.0]);
        // The crop tool leaves more room around it, but this one fits anyway.
        h.drag((700.0, 500.0), (400.0, 300.0));
        let c = h.p.crop.take().unwrap();
        assert!((c[2] - 0.5).abs() < 0.02 && (c[3] - 0.5).abs() < 0.02 && c[0] == 0.0, "{c:?}");

        h.p.draw.open = true;
        h.drag((200.0, 200.0), (400.0, 300.0));
        let l = h.p.history.now().layers.clone();
        assert!(matches!(&l[..], [l] if matches!(&l.kind, Kind::Pen { points, .. } if points.len() > 5)), "{l:?}");
        assert!((l[0].place.at[0] - 200.0 / 600.0).abs() < 0.01 && (l[0].place.at[1] - 150.0 / 600.0).abs() < 0.01, "{l:?}");

        h.p.draw.tool = Tool::Box;
        h.drag((300.0, 400.0), (500.0, 450.0));
        assert_eq!(h.p.history.now().layers.len(), 2);
        let id = h.p.draw.picked.expect("what was drawn is picked");

        // Moved, as one step to undo.
        h.p.draw.tool = Tool::Select;
        let at = |h: &Hand| h.p.history.now().layers.iter().find(|l| l.id == id).unwrap().place;
        let was = at(&h);
        h.drag((400.0, 425.0), (460.0, 365.0));
        let now = at(&h);
        assert!((now.at[0] - was.at[0] - 0.1).abs() < 0.01 && (now.at[1] - was.at[1] + 0.1).abs() < 0.01, "{was:?} {now:?}");
        h.p.history.undo();
        assert_eq!(at(&h), was);
        h.p.history.redo();

        // Bigger by a corner, then turned by the knob above it.
        h.drag((560.0, 390.0), (660.0, 415.0));
        assert!((at(&h).scale - 2.0).abs() < 0.1, "{:?}", at(&h));
        h.p.history.undo();
        h.drag((460.0, 316.0), (509.0, 365.0));
        assert!((at(&h).degrees - 90.0).abs() < 1.0, "{:?}", at(&h));
    }

    #[test]
    fn layers_are_arranged_and_undone() {
        let mut p = PictureUi::open("x".into(), vec![], &egui::Context::default());
        let l = || made(Tool::Box, &[[0.1, 0.1], [0.4, 0.4]], "", &Edit::default(), &Style::default()).unwrap();
        let (a, b) = (p.add_layer(l()).unwrap(), p.add_layer(l()).unwrap());
        let ids = |p: &PictureUi| p.history.now().layers.iter().map(|l| l.id).collect::<Vec<_>>();
        assert!(ids(&p) == [a, b] && p.changed());
        p.change(|e| assert!(arrange(e, a, "up") && arrange(e, a, "up") && !arrange(e, 0, "up")));
        assert_eq!(ids(&p), [b, a]);
        (p.draw.open, p.draw.picked) = (true, Some(b));
        assert!(p.remove_picked() && !p.remove_picked());
        assert_eq!(ids(&p), [a]);
        p.history.undo();
        p.history.undo();
        assert_eq!(ids(&p), [a, b]);
        assert!(made(Tool::Box, &[[0.1, 0.1], [0.1, 0.4]], "", &Edit::default(), &Style::default()).is_none());
        while p.add_layer(l()).is_ok() {}
        assert_eq!(ids(&p).len(), 300);

        let mut p = PictureUi::open("x".into(), vec![], &egui::Context::default());
        let dot = Shared(Arc::new(image::RgbaImage::new(1, 1)));
        let top = || Layer::new(next_id(), Kind::Picture { pixels: dot.clone(), wide: 0.1 }, [0.5; 2], [0; 3]);
        while p.add_layer(top()).is_ok() {}
        assert_eq!(ids(&p).len(), 20, "each can take tens of megabytes");
        assert!(p.add_layer(l()).is_ok(), "other layers still fit");
    }
}
