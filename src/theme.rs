//! Look and feel: a calm, Apple-like palette in dark (default) and light,
//! plus scrub's skins (Theme::all; picked from the toolbar's theme button),
//! system fonts where we can find them, roomy rounded controls.

use eframe::egui::{self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Stroke, Visuals};

#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub name: &'static str,
    pub dark: bool,
    pub bg: Color32,
    pub sidebar: Color32,
    pub panel: Color32,
    pub card: Color32,
    pub hover: Color32,
    pub selected: Color32,
    pub selected_strong: Color32,
    pub text: Color32,
    pub text_weak: Color32,
    pub text_faint: Color32,
    pub line: Color32,
    pub accent: Color32,
    pub danger: Color32,
    pub good: Color32,
    pub warn: Color32,
    pub folder: Color32,
    /// Button fill and its hover.
    pub button: Color32,
    pub button_hover: Color32,
    /// Text boxes and other sunken areas.
    pub extreme: Color32,
    /// Optional color sweep (up to 4 stops; `ngrad` 0 = none). Skins paint
    /// the space map's rings and the accent strip with it.
    pub grad: [Color32; 4],
    pub ngrad: u8,
}

impl Theme {
    pub fn dark() -> Self {
        Self {
            name: "Dark",
            dark: true,
            bg: Color32::from_rgb(28, 28, 30),
            sidebar: Color32::from_rgb(36, 36, 39),
            panel: Color32::from_rgb(32, 32, 35),
            card: Color32::from_rgb(44, 44, 48),
            hover: Color32::from_rgba_unmultiplied(255, 255, 255, 14),
            selected: Color32::from_rgba_unmultiplied(10, 132, 255, 56),
            selected_strong: Color32::from_rgb(10, 132, 255),
            text: Color32::from_rgb(242, 242, 247),
            text_weak: Color32::from_rgb(174, 174, 178),
            text_faint: Color32::from_rgb(110, 110, 115),
            line: Color32::from_rgba_unmultiplied(255, 255, 255, 22),
            accent: Color32::from_rgb(10, 132, 255),
            danger: Color32::from_rgb(255, 69, 58),
            good: Color32::from_rgb(48, 209, 88),
            warn: Color32::from_rgb(255, 159, 10),
            folder: Color32::from_rgb(100, 170, 255),
            button: Color32::from_rgb(52, 52, 57),
            button_hover: Color32::from_rgb(64, 64, 70),
            extreme: Color32::from_rgb(22, 22, 24),
            grad: [Color32::BLACK; 4],
            ngrad: 0,
        }
    }

    pub fn light() -> Self {
        Self {
            name: "Light",
            dark: false,
            bg: Color32::from_rgb(255, 255, 255),
            sidebar: Color32::from_rgb(242, 242, 245),
            panel: Color32::from_rgb(248, 248, 250),
            card: Color32::from_rgb(244, 244, 247),
            hover: Color32::from_rgba_unmultiplied(0, 0, 0, 12),
            selected: Color32::from_rgba_unmultiplied(0, 110, 245, 46),
            selected_strong: Color32::from_rgb(0, 122, 255),
            text: Color32::from_rgb(28, 28, 30),
            text_weak: Color32::from_rgb(99, 99, 102),
            text_faint: Color32::from_rgb(160, 160, 165),
            line: Color32::from_rgba_unmultiplied(0, 0, 0, 22),
            accent: Color32::from_rgb(0, 122, 255),
            danger: Color32::from_rgb(255, 59, 48),
            good: Color32::from_rgb(40, 180, 80),
            warn: Color32::from_rgb(230, 140, 0),
            folder: Color32::from_rgb(64, 150, 245),
            button: Color32::from_rgb(232, 232, 237),
            button_hover: Color32::from_rgb(220, 220, 226),
            extreme: Color32::from_rgb(236, 236, 240),
            grad: [Color32::BLACK; 4],
            ngrad: 0,
        }
    }

    pub fn get(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }

    /// Every built-in theme, in menu order. The skins come from scrub, so
    /// the two apps can wear the same look.
    pub fn all() -> Vec<Theme> {
        let rgb = |c: u32| ((c >> 16) as u8, (c >> 8) as u8, c as u8);
        let mut v = vec![Self::dark(), Self::light()];
        // scrub's default, from the VLC-Dark-Grey skin.
        let mut g = Self::dark();
        g.name = "Dark Grey";
        g.bg = Color32::from_rgb(0x26, 0x26, 0x26);
        g.sidebar = Color32::from_rgb(0x20, 0x20, 0x20);
        g.panel = Color32::from_rgb(0x23, 0x23, 0x23);
        g.card = Color32::from_rgb(0x30, 0x30, 0x30);
        g.text = Color32::from_rgb(0xD7, 0xD7, 0xD7);
        g.text_weak = Color32::from_rgb(0x8C, 0x8C, 0x8C);
        g.text_faint = Color32::from_rgb(0x6A, 0x6A, 0x6A);
        g.accent = Color32::from_rgb(0x5B, 0xA1, 0xE8);
        g.selected_strong = g.accent;
        g.selected = Color32::from_rgba_unmultiplied(0x5B, 0xA1, 0xE8, 56);
        g.folder = Color32::from_rgb(0x7A, 0xB4, 0xEE);
        g.button = Color32::from_rgb(0x3A, 0x3A, 0x3A);
        g.button_hover = Color32::from_rgb(0x48, 0x48, 0x48);
        g.extreme = Color32::from_rgb(0x1B, 0x1B, 0x1B);
        v.push(g);
        // Muted paper light, comfortable at night (scrub's "Light").
        let mut l = Self::light();
        l.name = "Paper";
        l.bg = Color32::from_rgb(0xE0, 0xDC, 0xD4);
        l.sidebar = Color32::from_rgb(0xD8, 0xD4, 0xCC);
        l.panel = Color32::from_rgb(0xDC, 0xD8, 0xD0);
        l.card = Color32::from_rgb(0xD4, 0xD0, 0xC7);
        l.text = Color32::from_rgb(0x33, 0x30, 0x2B);
        l.text_weak = Color32::from_rgb(0x66, 0x61, 0x5A);
        l.text_faint = Color32::from_rgb(0x8E, 0x88, 0x7F);
        l.accent = Color32::from_rgb(0x2F, 0x60, 0x9E);
        l.selected_strong = l.accent;
        l.selected = Color32::from_rgba_unmultiplied(0x2F, 0x60, 0x9E, 50);
        l.folder = Color32::from_rgb(0x3F, 0x74, 0xB4);
        l.button = Color32::from_rgb(0xCC, 0xC7, 0xBE);
        l.button_hover = Color32::from_rgb(0xC1, 0xBC, 0xB2);
        l.extreme = Color32::from_rgb(0xD0, 0xCB, 0xC2);
        v.push(l);
        let skins: [(&'static str, u32, &[u32]); 13] = [
            ("Soap", 0x15122A, &[0x7FE3F7, 0x9D8CFF, 0xF5A8DC, 0xFFE29A]),
            ("Sunset", 0x1E111C, &[0xFF9A3C, 0xFF5E7E, 0xB04AE0]),
            ("Aurora", 0x0B161A, &[0x4DF5A0, 0x2EC4D6, 0x7B6CF6]),
            ("Vaporwave", 0x1A102C, &[0xFF71CE, 0xB967FF, 0x01CDFE]),
            ("Ember", 0x171210, &[0xFF3D2E, 0xFF8A1F, 0xFFD15C]),
            ("Ocean", 0x081422, &[0x1E5BFF, 0x2EA8FF, 0x5CF2E6]),
            ("Kyiv", 0x0E162E, &[0x0057B7, 0x3D8BFF, 0xFFD500, 0xFFE86B]),
            ("Vyshyvanka", 0x160E0E, &[0xC8102E, 0xE83A3A, 0xF4EEE0, 0x2A2A2A]),
            ("Sunflower field", 0x121810, &[0x2E7D32, 0xFFC107, 0xFFD54F, 0x4FA3FF]),
            ("Carpathians", 0x0C1614, &[0x1B5E20, 0x43A047, 0x9FC5E8, 0xE3F2FD]),
            ("Kalyna", 0x180C10, &[0xB71C1C, 0xE53935, 0xFFCDD2, 0x6A9B3A]),
            ("Indigo Hour", 0x14102E, &[0x3FC8C8, 0x6B4FD8, 0xE86FB0, 0xF6B48F]),
            ("Morph", 0x16141C, &[0x7B8CFF, 0xC07BFF, 0xFF8CC0, 0xFFC87B]),
        ];
        for (name, base, stops) in skins {
            v.push(Self::skin(name, rgb(base), &stops.iter().map(|c| rgb(*c)).collect::<Vec<_>>()));
        }
        v
    }

    /// A dark skin built around a color sweep: neutrals tinted toward
    /// `base`, the accent from the middle of the sweep (as in scrub).
    fn skin(name: &'static str, base: (u8, u8, u8), stops: &[(u8, u8, u8)]) -> Theme {
        let (r, g, b) = base;
        let lift = |k: u8| Color32::from_rgb(r.saturating_add(k), g.saturating_add(k), b.saturating_add(k));
        let c = |s: (u8, u8, u8)| Color32::from_rgb(s.0, s.1, s.2);
        // Accent: the sweep's brightest-enough stop nearest the middle, so
        // white text on it still reads.
        let mid = stops[stops.len() / 2];
        let accent = c(mid);
        let mut grad = [Color32::BLACK; 4];
        for (i, s) in stops.iter().take(4).enumerate() {
            grad[i] = c(*s);
        }
        let [ar, ag, ab, _] = accent.to_array();
        Theme {
            name,
            dark: true,
            bg: lift(6),
            sidebar: lift(12),
            panel: lift(9),
            card: lift(20),
            hover: Color32::from_rgba_unmultiplied(255, 255, 255, 14),
            selected: Color32::from_rgba_unmultiplied(ar, ag, ab, 60),
            selected_strong: accent,
            text: Color32::from_rgb(0xF0, 0xEC, 0xF4),
            text_weak: Color32::from_rgb(0xA4, 0x9C, 0xAE),
            text_faint: Color32::from_rgb(0x74, 0x6E, 0x80),
            line: Color32::from_rgba_unmultiplied(255, 255, 255, 22),
            accent,
            danger: Color32::from_rgb(255, 69, 58),
            good: Color32::from_rgb(48, 209, 88),
            warn: Color32::from_rgb(255, 159, 10),
            folder: c(stops[0]),
            button: lift(30),
            button_hover: lift(42),
            extreme: Color32::from_rgb(r / 2, g / 2, b / 2),
            grad,
            ngrad: stops.len().min(4) as u8,
        }
    }

    /// The theme called `name`; an unknown or empty name falls back to
    /// Dark or Light (settings from before themes had only `dark`).
    pub fn named(name: &str, dark: bool) -> Theme {
        Self::all().into_iter().find(|t| t.name == name).unwrap_or_else(|| Self::get(dark))
    }

    /// Color `t` (0..1) along the sweep; the accent when there is none.
    pub fn sample(&self, t: f32) -> Color32 {
        let n = self.ngrad as usize;
        match n {
            0 => self.accent,
            1 => self.grad[0],
            _ => {
                let x = t.clamp(0.0, 1.0) * (n - 1) as f32;
                let i = (x.floor() as usize).min(n - 2);
                let f = x - i as f32;
                let (a, b) = (self.grad[i], self.grad[i + 1]);
                let mix = |p: u8, q: u8| (p as f32 + (q as f32 - p as f32) * f).round() as u8;
                Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
            }
        }
    }

    /// The space map's color for slice `i` of `n` at ring `depth`: the
    /// theme's sweep if it has one, else distinct hues.
    pub fn ring(&self, i: usize, n: usize, depth: usize) -> Color32 {
        if self.ngrad < 2 {
            return ring_color(i, depth, self.dark);
        }
        let base = self.sample(if n <= 1 { 0.5 } else { (i % n) as f32 / (n - 1) as f32 });
        let t = (depth as f32 * 0.13).min(0.6);
        let mix = |c: u8| (c as f32 * (1.0 - t) + 255.0 * t) as u8;
        Color32::from_rgb(mix(base.r()), mix(base.g()), mix(base.b()))
    }

    pub fn apply(&self, ctx: &egui::Context) {
        let mut v = if self.dark { Visuals::dark() } else { Visuals::light() };
        v.panel_fill = self.bg;
        v.window_fill = self.card;
        v.extreme_bg_color = self.extreme;
        v.faint_bg_color = self.panel;
        v.override_text_color = Some(self.text);
        v.hyperlink_color = self.accent;
        v.selection.bg_fill = self.selected_strong.gamma_multiply(0.55);
        v.selection.stroke = Stroke::new(1.0_f32, self.text);
        v.window_corner_radius = CornerRadius::same(12);
        v.menu_corner_radius = CornerRadius::same(10);
        v.window_stroke = Stroke::new(1.0_f32, self.line);
        v.window_shadow = egui::epaint::Shadow { offset: [0, 8], blur: 28, spread: 0, color: Color32::from_black_alpha(if self.dark { 120 } else { 40 }) };
        v.popup_shadow = egui::epaint::Shadow { offset: [0, 6], blur: 20, spread: 0, color: Color32::from_black_alpha(if self.dark { 110 } else { 36 }) };
        let r = CornerRadius::same(7);
        for w in [&mut v.widgets.noninteractive, &mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
            w.corner_radius = r;
        }
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, self.line);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, self.text_weak);
        // Buttons get a soft fill so they read as buttons in both themes.
        v.widgets.inactive.weak_bg_fill = self.button;
        v.widgets.inactive.bg_fill = self.card;
        v.widgets.inactive.bg_stroke = Stroke::NONE;
        v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, self.text);
        v.widgets.hovered.weak_bg_fill = self.button_hover;
        v.widgets.hovered.bg_fill = self.hover;
        v.widgets.hovered.bg_stroke = Stroke::NONE;
        v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, self.text);
        v.widgets.active.weak_bg_fill = self.selected;
        v.widgets.active.bg_fill = self.selected;
        v.widgets.active.bg_stroke = Stroke::NONE;
        v.widgets.open.weak_bg_fill = self.hover;
        ctx.set_visuals(v);
        ctx.style_mut(|s| {
            s.spacing.item_spacing = egui::vec2(8.0, 6.0);
            s.spacing.button_padding = egui::vec2(10.0, 5.0);
            s.spacing.menu_margin = egui::Margin::same(6);
            s.spacing.interact_size.y = 26.0;
            // Solid bars: content is laid out beside the bar, never under it.
            s.spacing.scroll = egui::style::ScrollStyle::solid();
            s.spacing.scroll.bar_width = 8.0;
            s.spacing.scroll.bar_inner_margin = 4.0;
            s.spacing.scroll.bar_outer_margin = 2.0;
            s.interaction.selectable_labels = false;
            use egui::{FontId, TextStyle};
            s.text_styles = [
                (TextStyle::Small, FontId::new(11.5, FontFamily::Proportional)),
                (TextStyle::Body, FontId::new(13.5, FontFamily::Proportional)),
                (TextStyle::Button, FontId::new(13.5, FontFamily::Proportional)),
                (TextStyle::Heading, FontId::new(22.0, FontFamily::Proportional)),
                (TextStyle::Monospace, FontId::new(12.5, FontFamily::Monospace)),
            ]
            .into();
        });
    }
}

/// A box to tick. egui fills it with the color of the window it's in, so it
/// needs an edge to be seen while it's empty.
pub fn tick_box(ui: &mut egui::Ui, on: &mut bool, text: impl Into<egui::WidgetText>) -> egui::Response {
    tick_box_if(ui, true, on, text)
}

/// The same, grayed out unless `can`.
pub fn tick_box_if(ui: &mut egui::Ui, can: bool, on: &mut bool, text: impl Into<egui::WidgetText>) -> egui::Response {
    let was = ui.visuals().widgets.clone();
    let edge = was.noninteractive.fg_stroke;
    let w = &mut ui.visuals_mut().widgets;
    for v in [&mut w.inactive, &mut w.hovered, &mut w.active] {
        v.bg_stroke = edge;
        v.corner_radius = CornerRadius::same(3); // rounder is a radio button
    }
    let r = ui.add_enabled(can, egui::Checkbox::new(on, text));
    ui.visuals_mut().widgets = was;
    r
}

/// Use the system's UI font: Segoe UI Variable / Segoe UI on Windows,
/// Ubuntu / Cantarell / Inter on Linux. egui's own fonts stay as fallbacks
/// (they carry the symbols and emoji).
pub fn install_fonts(ctx: &egui::Context) {
    let candidates: &[&str] = if cfg!(windows) {
        &[r"C:\Windows\Fonts\SegUIVar.ttf", r"C:\Windows\Fonts\segoeui.ttf"]
    } else if cfg!(target_os = "macos") {
        &["/System/Library/Fonts/SFNS.ttf", "/System/Library/Fonts/Helvetica.ttc"]
    } else {
        &[
            "/usr/share/fonts/truetype/ubuntu/Ubuntu[wdth,wght].ttf",
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
            "/usr/share/fonts/opentype/inter/Inter-Regular.otf",
            "/usr/share/fonts/cantarell/Cantarell-VF.otf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ]
    };
    let mut fonts = FontDefinitions::default();
    let mut added = false;
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts.font_data.insert("system".into(), std::sync::Arc::new(FontData::from_owned(bytes)));
            fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "system".into());
            added = true;
            break;
        }
    }
    // CJK and other scripts in file names: Windows' own fonts as fallbacks.
    if cfg!(windows) {
        for (key, path) in [("cjk", r"C:\Windows\Fonts\YuGothM.ttc"), ("symbols", r"C:\Windows\Fonts\seguisym.ttf")] {
            if let Ok(bytes) = std::fs::read(path) {
                fonts.font_data.insert(key.into(), std::sync::Arc::new(FontData::from_owned(bytes)));
                fonts.families.entry(FontFamily::Proportional).or_default().push(key.into());
            }
        }
    }
    if added || cfg!(windows) {
        ctx.set_fonts(fonts);
    }
}

/// Category colors for charts (stable per category id).
pub fn category_color(id: &str, dark: bool) -> Color32 {
    let (r, g, b) = match id {
        "movies" => (255, 69, 58),
        "tv" => (255, 125, 70),
        "private" => (200, 90, 160),
        "video" => (255, 159, 10),
        "games" => (191, 90, 242),
        "code" => (100, 210, 255),
        "buildjunk" => (120, 140, 160),
        "photos" => (48, 209, 88),
        "music" => (255, 55, 95),
        "docs" => (10, 132, 255),
        "archives" => (172, 142, 104),
        "apps" => (94, 92, 230),
        "junk" => (142, 142, 147),
        "system" => (90, 90, 96),
        _ => (99, 210, 190),
    };
    let c = Color32::from_rgb(r, g, b);
    if dark { c } else { c.gamma_multiply(0.92) }
}

/// Distinct hues for the sunburst's top-level slices.
pub fn ring_color(i: usize, depth: usize, dark: bool) -> Color32 {
    const HUES: [(u8, u8, u8); 10] = [
        (10, 132, 255),
        (48, 209, 88),
        (255, 159, 10),
        (191, 90, 242),
        (255, 69, 58),
        (100, 210, 255),
        (255, 214, 10),
        (255, 55, 95),
        (94, 92, 230),
        (99, 230, 190),
    ];
    let (r, g, b) = HUES[i % HUES.len()];
    // Deeper rings get lighter (dark mode) or paler (light mode).
    let t = (depth as f32 * if dark { 0.13 } else { 0.16 }).min(0.6);
    let mix = |c: u8| -> u8 {
        let target = 255.0;
        (c as f32 * (1.0 - t) + target * t) as u8
    };
    Color32::from_rgb(mix(r), mix(g), mix(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apart(a: Color32, b: Color32) -> f32 {
        let light = |c: Color32| 0.2126 * egui::Rgba::from(c).r() + 0.7152 * egui::Rgba::from(c).g() + 0.0722 * egui::Rgba::from(c).b() + 0.05;
        light(a).max(light(b)) / light(a).min(light(b))
    }

    /// Empty and ticked, resting and under the mouse, in every theme.
    #[test]
    fn a_tick_box_can_be_seen() {
        for th in Theme::all() {
            for (mut on, hover) in [(false, false), (false, true), (true, false)] {
                let ctx = egui::Context::default();
                th.apply(&ctx);
                let (mut shapes, mut at, mut after) = (Vec::new(), egui::Pos2::ZERO, Stroke::NONE);
                for _ in 0..3 {
                    let events = if hover { vec![egui::Event::PointerMoved(at)] } else { vec![] };
                    let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 200.0))), events, ..Default::default() };
                    shapes = ctx.run(input, |ctx| {
                        egui::Window::new("w").fade_in(false).show(ctx, |ui| {
                            at = tick_box(ui, &mut on, "Words").rect.left_center() + egui::vec2(8.0, 0.0);
                            after = ui.visuals().widgets.inactive.bg_stroke;
                        });
                    }).shapes;
                }
                let (edge, round) = shapes.iter().find_map(|s| match &s.shape {
                    egui::Shape::Rect(r) if r.rect.contains(at) && r.rect.width() < 24.0 => Some((r.stroke, r.corner_radius)),
                    _ => None,
                }).unwrap();
                assert!(edge.width >= 1.0 && [th.card, th.panel, th.bg, th.extreme].iter().all(|b| apart(edge.color, *b) >= 3.0), "{} {on} {hover}: {edge:?}", th.name);
                assert_eq!(round, CornerRadius::same(3));
                assert_eq!(after, Stroke::NONE, "only the box gets one");
            }
        }
    }

    /// egui's own is one nobody sees. However it's made, its name is there:
    /// `ui.checkbox`, `Checkbox::new`, `Checkbox::without_text`.
    #[test]
    fn every_box_is_a_tick_box() {
        let (mut left, mut found) = (vec![std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/src"))], Vec::new());
        while let Some(d) = left.pop() {
            for p in std::fs::read_dir(d).unwrap().map(|e| e.unwrap().path()) {
                if p.is_dir() {
                    left.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let n = std::fs::read_to_string(&p).unwrap().to_lowercase().matches(concat!("check", "box")).count();
                    if n > 0 {
                        found.push(p.file_name().unwrap().to_string_lossy().into_owned());
                    }
                }
            }
        }
        assert_eq!(found, ["theme.rs"]);
    }
}
