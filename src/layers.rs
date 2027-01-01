//! What lies on top of a picture: drawing, shapes, text, other pictures and
//! black-out. Each layer draws itself onto the pixels when the picture is
//! shown or saved. Until then it can be moved, changed or removed.

use std::sync::{Arc, OnceLock};

use ab_glyph::{Font, FontArc, PxScale, ScaleFont};
use image::RgbaImage;

use crate::tone::each_row;

/// Where a layer lies. Lengths are parts of the picture's longest side, so a
/// small copy of the picture looks the same.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    /// The layer's middle, from the picture's top left corner.
    pub at: [f32; 2],
    pub scale: f32,
    /// To the right.
    pub degrees: f32,
    pub mirrored: bool,
}

impl Place {
    pub fn new(at: [f32; 2]) -> Self {
        Place { at, scale: 1.0, degrees: 0.0, mirrored: false }
    }

    pub fn to_picture(self, [x, y]: [f32; 2]) -> [f32; 2] {
        let (sin, cos) = self.degrees.to_radians().sin_cos();
        let x = if self.mirrored { -x } else { x } * self.scale;
        let y = y * self.scale;
        [self.at[0] + x * cos - y * sin, self.at[1] + x * sin + y * cos]
    }

    pub fn to_layer(self, [x, y]: [f32; 2]) -> [f32; 2] {
        let (sin, cos) = self.degrees.to_radians().sin_cos();
        let (x, y) = (x - self.at[0], y - self.at[1]);
        let by = self.scale.max(1e-6);
        let (lx, ly) = ((x * cos + y * sin) / by, (y * cos - x * sin) / by);
        [if self.mirrored { -lx } else { lx }, ly]
    }
}

/// Shared pixels: the same ones, not equal ones, when compared. Every undo
/// step has a copy of the list, and it's compared on each frame.
#[derive(Clone)]
pub struct Shared(pub Arc<RgbaImage>);

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} x {}", self.0.width(), self.0.height())
    }
}

impl PartialEq for Shared {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Lengths as in `Place`, from the layer's middle.
#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Pen { points: Arc<Vec<[f32; 2]>>, wide: f32 },
    /// The head is at the second point.
    Arrow { from: [f32; 2], to: [f32; 2], wide: f32 },
    /// Half its width and height. No line width: filled.
    Box { half: [f32; 2], line: Option<f32> },
    Oval { half: [f32; 2], line: Option<f32> },
    /// How high a line is.
    Text { text: String, high: f32 },
    /// How wide it is.
    Picture { pixels: Shared, wide: f32 },
    /// Nothing below it is left in the saved picture.
    BlackOut { half: [f32; 2] },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blend {
    Normal,
    Multiply,
    Screen,
    Overlay,
}

pub const BLENDS: [Blend; 4] = [Blend::Normal, Blend::Multiply, Blend::Screen, Blend::Overlay];

impl Blend {
    pub fn label(self) -> &'static str {
        match self {
            Blend::Normal => "Normal",
            Blend::Multiply => "Multiply",
            Blend::Screen => "Screen",
            Blend::Overlay => "Overlay",
        }
    }

    /// Both 0 to 1.
    fn mix(self, below: f32, above: f32) -> f32 {
        match self {
            Blend::Normal => above,
            Blend::Multiply => below * above,
            Blend::Screen => below + above - below * above,
            Blend::Overlay if below <= 0.5 => 2.0 * below * above,
            Blend::Overlay => 1.0 - 2.0 * (1.0 - below) * (1.0 - above),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Layer {
    /// Stays the same while the layer changes.
    pub id: u64,
    pub kind: Kind,
    pub place: Place,
    pub color: [u8; 3],
    /// 0 to 100.
    pub opacity: f32,
    pub blend: Blend,
    pub hidden: bool,
}

impl Layer {
    pub fn new(id: u64, kind: Kind, at: [f32; 2], color: [u8; 3]) -> Self {
        Layer { id, kind, place: Place::new(at), color, opacity: 100.0, blend: Blend::Normal, hidden: false }
    }

    /// Half its width and height, before it's scaled and turned.
    pub fn half(&self) -> [f32; 2] {
        match &self.kind {
            Kind::Pen { points, wide } => {
                let most = |i: usize| points.iter().map(|p| p[i].abs()).fold(0.0, f32::max) + wide / 2.0;
                [most(0), most(1)]
            }
            Kind::Arrow { from, to, wide } => {
                let room = head(*from, *to, *wide) + wide / 2.0;
                [from[0].abs().max(to[0].abs()) + room, from[1].abs().max(to[1].abs()) + room]
            }
            Kind::Box { half, line } | Kind::Oval { half, line } => half.map(|v| v + line.unwrap_or(0.0) / 2.0),
            Kind::Text { text, high } => {
                // Any size does: letters grow evenly.
                let (w, h) = text_size(text, 100.0);
                [w * high / 200.0, h * high / 200.0]
            }
            Kind::Picture { pixels, wide } => [wide / 2.0, wide / 2.0 * pixels.0.height() as f32 / pixels.0.width().max(1) as f32],
            Kind::BlackOut { half } => *half,
        }
    }

    /// Whether a point of the picture is on it, give or take `near`.
    pub fn hit(&self, point: [f32; 2], near: f32) -> bool {
        let near = near / self.place.scale.max(1e-6);
        let p = self.place.to_layer(point);
        match &self.kind {
            Kind::Pen { points, wide } => far(points, p) <= wide / 2.0 + near,
            Kind::Arrow { from, to, wide } => lines_of_arrow(*from, *to, *wide).iter().any(|l| far(l, p) <= wide / 2.0 + near),
            _ => {
                let h = self.half();
                p[0].abs() <= h[0] + near && p[1].abs() <= h[1] + near
            }
        }
    }

    fn draw(&self, img: &mut RgbaImage, long: f32) {
        let (w, h) = (img.width() as usize, img.height() as usize);
        let opacity = if self.opacity.is_finite() { self.opacity.clamp(0.0, 100.0) / 100.0 } else { 1.0 };
        let px = self.place.scale * long;
        if self.hidden || w == 0 || px <= 0.0 || !px.is_finite() || !self.place.at.iter().chain([&self.place.degrees]).all(|v| v.is_finite()) {
            return;
        }
        // The part of the picture it can touch.
        let half = self.half();
        let corners = [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0], [-1.0, 1.0]].map(|[x, y]| self.place.to_picture([x * half[0], y * half[1]]));
        let side = |i: usize, all: usize| {
            let (a, b) = corners.iter().fold((f32::MAX, f32::MIN), |(a, b), c| (a.min(c[i] * long), b.max(c[i] * long)));
            ((a - 2.0).max(0.0) as usize, ((b + 3.0).max(0.0) as usize).min(all))
        };
        let ((left, right), (top, bottom)) = (side(0, w), side(1, h));
        if left >= right || top >= bottom {
            return;
        }
        let ink = self.color.map(|c| c as f32 / 255.0);
        let text = match &self.kind {
            Kind::Text { text, high } => Some(written(text, high * px)),
            _ => None,
        };
        // Shrunk first: picking single pixels out of a big one would flicker.
        let small = match &self.kind {
            Kind::Picture { pixels, wide } => {
                let to = ((wide * px).round().max(1.0) as u32).min(pixels.0.width());
                let high = ((to as f32 / pixels.0.width().max(1) as f32 * pixels.0.height() as f32).round() as u32).max(1);
                Some(if to < pixels.0.width() { Arc::new(crate::picture::resized(&pixels.0, to, high)) } else { pixels.0.clone() })
            }
            _ => None,
        };
        // Lines as the pieces they're made of: a row looks only at those near it.
        let on_it = |p: [f32; 2]| self.place.to_picture(p).map(|v| v * long);
        let (pieces, thick): (Vec<[[f32; 2]; 2]>, f32) = match &self.kind {
            Kind::Pen { points, wide } if points.len() == 1 => (vec![[on_it(points[0]); 2]], *wide),
            Kind::Pen { points, wide } => (points.windows(2).map(|s| [on_it(s[0]), on_it(s[1])]).collect(), *wide),
            Kind::Arrow { from, to, wide } => (lines_of_arrow(*from, *to, *wide).map(|l| l.map(on_it)).to_vec(), *wide),
            _ => (Vec::new(), 0.0),
        };
        let thick = thick * px / 2.0;
        each_row(&mut img.as_mut()[top * w * 4..bottom * w * 4], w * 4, |y, row| {
            let y = (top + y) as f32 + 0.5;
            let mut lines = vec![0.0f32; if pieces.is_empty() { 0 } else { right - left }];
            for [a, b] in &pieces {
                let reach = thick + 1.0;
                if y < a[1].min(b[1]) - reach || y > a[1].max(b[1]) + reach {
                    continue;
                }
                let from = ((a[0].min(b[0]) - reach).max(left as f32) as usize).min(right);
                let to = ((a[0].max(b[0]) + reach + 1.0).max(0.0) as usize).clamp(from, right);
                for x in from..to {
                    let out = far(&[*a, *b], [x as f32 + 0.5, y]) - thick;
                    lines[x - left] = lines[x - left].max((0.5 - out).clamp(0.0, 1.0));
                }
            }
            for (i, to) in row[left * 4..right * 4].chunks_exact_mut(4).enumerate() {
                let x = (left + i) as f32 + 0.5;
                let p = self.place.to_layer([x / long, y / long]);
                // How far outside the edge, in pixels of the picture.
                let edge = |out: f32| (0.5 - out * px).clamp(0.0, 1.0);
                let round = |d: f32, line: Option<f32>| edge(line.map_or(d, |l| d.abs() - l / 2.0));
                let (color, part) = match &self.kind {
                    Kind::Pen { .. } | Kind::Arrow { .. } => (ink, lines.get(i).copied().unwrap_or(0.0)),
                    Kind::Box { half, line } => (ink, round(out_of_box(p, *half), *line)),
                    Kind::Oval { half, line } => (ink, round(out_of_oval(p, *half), *line)),
                    Kind::Text { .. } => {
                        let t = text.as_ref().expect("made above");
                        let on = px * t.by;
                        (ink, t.at(p[0] * on + t.wide as f32 / 2.0 - 0.5, p[1] * on + t.high as f32 / 2.0 - 0.5))
                    }
                    Kind::Picture { .. } => {
                        let i = small.as_ref().expect("made above");
                        let (pw, ph) = (i.width() as f32, i.height() as f32);
                        let part = edge(out_of_box(p, half));
                        let (sx, sy) = ((p[0] / half[0] + 1.0) / 2.0 * pw - 0.5, (p[1] / half[1] + 1.0) / 2.0 * ph - 0.5);
                        let c = crate::picture::between(i, sx.clamp(0.0, pw - 1.0), sy.clamp(0.0, ph - 1.0)).0;
                        ([c[0], c[1], c[2]].map(|v| v as f32 / 255.0), part * c[3] as f32 / 255.0)
                    }
                    Kind::BlackOut { half } => {
                        // A pixel that's touched at all is gone: a mix would
                        // still tell what was there.
                        if out_of_box(p, *half) * px < 0.75 {
                            to.copy_from_slice(&[0, 0, 0, 255]);
                        }
                        continue;
                    }
                };
                let part = part * opacity;
                if part <= 0.0 {
                    continue;
                }
                let under = to[3] as f32 / 255.0;
                let all = part + under * (1.0 - part);
                for c in 0..3 {
                    let b = to[c] as f32 / 255.0;
                    let mixed = (1.0 - under) * color[c] + under * self.blend.mix(b, color[c]);
                    to[c] = ((part * mixed + (1.0 - part) * under * b) / all * 255.0).round().clamp(0.0, 255.0) as u8;
                }
                to[3] = (all * 255.0).round() as u8;
            }
        });
    }
}

/// Draws them all onto the whole picture, the first one lowest.
pub fn draw(layers: &[Arc<Layer>], img: &mut RgbaImage) {
    let long = img.width().max(img.height()) as f32;
    layers.iter().for_each(|l| l.draw(img, long));
}

/// Whether text on a picture with this long side is drawn smaller and
/// stretched so much that it shows. `after`: below 1 if the picture is made
/// smaller afterwards, which hides it again.
pub fn soft_text(layers: &[Arc<Layer>], long: f32, after: f32) -> bool {
    layers.iter().any(|l| match &l.kind {
        Kind::Text { text, high } if !l.hidden && (l.opacity > 0.0 || !l.opacity.is_finite()) && !text.trim().is_empty() => {
            let wanted = high * l.place.scale * long;
            drawn_at(text, wanted) < wanted * after.min(1.0) * 0.9
        }
        _ => false,
    })
}

/// How far a point is from a line through these points.
fn far(points: &[[f32; 2]], p: [f32; 2]) -> f32 {
    let one = |a: [f32; 2], b: [f32; 2]| {
        let (d, q) = ([b[0] - a[0], b[1] - a[1]], [p[0] - a[0], p[1] - a[1]]);
        let all = d[0] * d[0] + d[1] * d[1];
        let t = if all > 0.0 { ((q[0] * d[0] + q[1] * d[1]) / all).clamp(0.0, 1.0) } else { 0.0 };
        (q[0] - d[0] * t).powi(2) + (q[1] - d[1] * t).powi(2)
    };
    match points {
        [] => f32::MAX,
        [a] => one(*a, *a).sqrt(),
        _ => points.windows(2).map(|s| one(s[0], s[1])).fold(f32::MAX, f32::min).sqrt(),
    }
}

/// How long the lines of an arrow's head are.
fn head(from: [f32; 2], to: [f32; 2], wide: f32) -> f32 {
    (wide * 4.5).min((to[0] - from[0]).hypot(to[1] - from[1]) * 0.6)
}

pub fn lines_of_arrow(from: [f32; 2], to: [f32; 2], wide: f32) -> [[[f32; 2]; 2]; 3] {
    let back = (from[1] - to[1]).atan2(from[0] - to[0]);
    let long = head(from, to, wide);
    let barb = |by: f32| [to[0] + (back + by).cos() * long, to[1] + (back + by).sin() * long];
    [[from, to], [to, barb(0.5)], [to, barb(-0.5)]]
}

/// Below 0: inside.
fn out_of_box(p: [f32; 2], half: [f32; 2]) -> f32 {
    let d = [p[0].abs() - half[0], p[1].abs() - half[1]];
    d[0].max(0.0).hypot(d[1].max(0.0)) + d[0].max(d[1]).min(0.0)
}

fn out_of_oval(p: [f32; 2], half: [f32; 2]) -> f32 {
    let [a, b] = half.map(|v| v.max(1e-6));
    let (k, slope) = ((p[0] / a).hypot(p[1] / b), (p[0] / (a * a)).hypot(p[1] / (b * b)));
    if slope < 1e-9 { -a.min(b) } else { k * (k - 1.0) / slope }
}

/// The font of the rest of the program, or the one that's built in.
fn font() -> &'static FontArc {
    static FONT: OnceLock<FontArc> = OnceLock::new();
    FONT.get_or_init(|| {
        let system = [r"C:\Windows\Fonts\segoeui.ttf", "/System/Library/Fonts/Helvetica.ttc", "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"];
        system.iter().find_map(|p| FontArc::try_from_vec(std::fs::read(p).ok()?).ok()).unwrap_or_else(|| {
            let ours = eframe::egui::FontDefinitions::default();
            FontArc::try_from_vec(ours.font_data["Ubuntu-Light"].font.to_vec()).expect("the built-in font")
        })
    })
}

/// Reads the font now, so the window's thread doesn't have to later.
pub fn get_font() {
    font();
}

/// Letters as coverage, 0 to 255.
struct Written {
    wide: usize,
    high: usize,
    ink: Vec<u8>,
    /// Its size to the size asked for: below 1 if that would take too much memory.
    by: f32,
}

impl Written {
    fn at(&self, x: f32, y: f32) -> f32 {
        let (x0, y0) = (x.floor(), y.floor());
        let (fx, fy) = (x - x0, y - y0);
        let one = |x: f32, y: f32| {
            let inside = x >= 0.0 && y >= 0.0 && (x as usize) < self.wide && (y as usize) < self.high;
            if inside { self.ink[y as usize * self.wide + x as usize] as f32 / 255.0 } else { 0.0 }
        };
        one(x0, y0) * (1.0 - fx) * (1.0 - fy) + one(x0 + 1.0, y0) * fx * (1.0 - fy) + one(x0, y0 + 1.0) * (1.0 - fx) * fy + one(x0 + 1.0, y0 + 1.0) * fx * fy
    }
}

/// Every letter with its left edge and its line, and the widest line.
fn letters(text: &str, high: f32) -> (Vec<(ab_glyph::GlyphId, f32, usize)>, f32, usize) {
    let f = font().as_scaled(PxScale::from(high));
    let (mut all, mut widest, mut lines) = (Vec::new(), 0.0f32, 0);
    for (n, line) in text.split('\n').enumerate() {
        let (mut x, mut last) = (0.0, None);
        for c in line.chars().filter(|c| !c.is_control()) {
            let id = f.glyph_id(c);
            x += last.map_or(0.0, |l| f.kern(l, id));
            all.push((id, x, n));
            x += f.h_advance(id);
            last = Some(id);
        }
        widest = widest.max(x);
        lines = n + 1;
    }
    (all, widest, lines)
}

fn text_size(text: &str, high: f32) -> (f32, f32) {
    let (_, wide, lines) = letters(text, high);
    (wide, lines as f32 * high)
}

/// Bytes for the letters of one layer. One letter takes four for each of its
/// pixels while it's drawn, so it has a limit of its own.
const MOST_INK: f32 = 100e6;
const HIGHEST: f32 = 4000.0;

fn drawn_at(text: &str, wanted: f32) -> f32 {
    let (w, h) = text_size(text, 100.0);
    wanted.min((MOST_INK / (w * h).max(1.0)).sqrt() * 100.0).min(HIGHEST)
}

/// Letters too big for that are made smaller and stretched: a little softer,
/// but all there, as the small copy on the screen shows them.
fn written(text: &str, wanted: f32) -> Written {
    // Never asked for: a layer's height and a picture's sides have limits.
    if !wanted.is_finite() || wanted <= 0.0 {
        return Written { wide: 0, high: 0, ink: Vec::new(), by: 1.0 };
    }
    let high = drawn_at(text, wanted);
    let (all, wide, lines) = letters(text, high);
    let (w, h) = ((wide.ceil() as usize).max(1), ((lines as f32 * high).ceil() as usize).max(1));
    let mut ink = vec![0u8; w * h];
    let up = font().as_scaled(PxScale::from(high)).ascent();
    for (id, x, line) in all {
        let g = id.with_scale_and_position(PxScale::from(high), ab_glyph::point(x, up + line as f32 * high));
        let Some(o) = font().outline_glyph(g) else { continue };
        let b = o.px_bounds();
        o.draw(|gx, gy, part| {
            let (x, y) = (b.min.x as isize + gx as isize, b.min.y as isize + gy as isize);
            if (0..w as isize).contains(&x) && (0..h as isize).contains(&y) {
                let i = &mut ink[y as usize * w + x as usize];
                *i = i.saturating_add((part * 255.0).round() as u8);
            }
        });
    }
    Written { wide: w, high: h, ink, by: high / wanted }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    const RED: [u8; 3] = [255, 0, 0];

    fn white(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_pixel(w, h, Rgba([255, 255, 255, 255]))
    }

    fn on(mut img: RgbaImage, l: Layer) -> RgbaImage {
        draw(&[Arc::new(l)], &mut img);
        img
    }

    #[test]
    fn a_place_goes_there_and_back() {
        for mirrored in [false, true] {
            let p = Place { at: [0.3, 0.6], scale: 1.7, degrees: 33.0, mirrored };
            let q = p.to_layer(p.to_picture([0.12, -0.4]));
            assert!((q[0] - 0.12).abs() < 1e-5 && (q[1] + 0.4).abs() < 1e-5);
        }
        // A quarter turn to the right: what was right is at the bottom.
        let p = Place { degrees: 90.0, ..Place::new([0.5, 0.5]) };
        let q = p.to_picture([0.1, 0.0]);
        assert!((q[0] - 0.5).abs() < 1e-5 && (q[1] - 0.6).abs() < 1e-5);
    }

    #[test]
    fn shapes_land_where_they_should() {
        let i = on(white(200, 100), Layer::new(1, Kind::Box { half: [0.1, 0.05], line: None }, [0.5, 0.25], RED));
        assert_eq!(i.get_pixel(100, 50).0, [255, 0, 0, 255]);
        assert_eq!(i.get_pixel(81, 41).0, [255, 0, 0, 255]);
        assert_eq!(i.get_pixel(78, 50).0, [255; 4]);
        assert_eq!(i.get_pixel(100, 38).0, [255; 4]);
        let i = on(white(200, 100), Layer::new(1, Kind::Oval { half: [0.2, 0.1], line: Some(0.02) }, [0.5, 0.25], RED));
        assert_eq!(i.get_pixel(100, 50).0, [255; 4], "only the line");
        assert_eq!(i.get_pixel(140, 50).0, [255, 0, 0, 255]);
        assert_eq!(i.get_pixel(138, 32).0, [255; 4], "round corners");
        let pen = Kind::Pen { points: Arc::new(vec![[-0.2, 0.0], [0.2, 0.0]]), wide: 0.04 };
        let i = on(white(200, 100), Layer::new(1, pen, [0.5, 0.25], RED));
        assert_eq!((i.get_pixel(70, 50).0, i.get_pixel(70, 60).0), ([255, 0, 0, 255], [255; 4]));
        let arrow = Kind::Arrow { from: [-0.3, 0.0], to: [0.3, 0.0], wide: 0.02 };
        let i = on(white(200, 100), Layer::new(1, arrow, [0.5, 0.25], RED));
        let red = |x: u32| (0..100).filter(|y| i.get_pixel(x, *y).0[1] < 128).count();
        assert!(red(150) > red(60), "the head is at the end");
    }

    #[test]
    fn nothing_is_left_under_a_black_out() {
        // Turned, half see-through, blended, on a see-through picture.
        let secret = RgbaImage::from_fn(200, 200, |x, y| Rgba([(x * 7 % 255) as u8, (y * 5 % 255) as u8, 200, 60]));
        let other = RgbaImage::from_fn(200, 200, |x, y| Rgba([(y * 3 % 255) as u8, (x * 11 % 255) as u8, 10, 255]));
        let mut l = Layer::new(1, Kind::BlackOut { half: [0.2, 0.1] }, [0.5, 0.5], RED);
        (l.opacity, l.blend, l.place.degrees) = (20.0, Blend::Screen, 30.0);
        let (a, b) = (on(secret.clone(), l.clone()), on(other.clone(), l.clone()));
        let mut gone = 0;
        for (x, y, p) in a.enumerate_pixels() {
            let inside = out_of_box(l.place.to_layer([(x as f32 + 0.5) / 200.0, (y as f32 + 0.5) / 200.0]), [0.2, 0.1]) <= 0.5 / 200.0;
            if inside {
                assert_eq!((p.0, b.get_pixel(x, y).0), ([0, 0, 0, 255], [0, 0, 0, 255]));
                gone += 1;
            } else if p.0 != [0, 0, 0, 255] {
                assert_eq!(p, secret.get_pixel(x, y), "either gone or as it was");
            }
        }
        assert!(gone > 3000);
    }

    #[test]
    fn opacity_blending_and_hidden() {
        let gray = RgbaImage::from_pixel(50, 50, Rgba([128, 128, 128, 255]));
        let l = |blend, opacity, hidden| Layer { blend, opacity, hidden, ..Layer::new(1, Kind::Box { half: [0.5, 0.5], line: None }, [0.5, 0.5], [255, 255, 0]) };
        let at = |l: Layer| on(gray.clone(), l).get_pixel(25, 25).0;
        assert_eq!(at(l(Blend::Normal, 100.0, false)), [255, 255, 0, 255]);
        assert_eq!(at(l(Blend::Normal, 50.0, false)), [192, 192, 64, 255]);
        assert_eq!(at(l(Blend::Multiply, 100.0, false)), [128, 128, 0, 255]);
        assert_eq!(at(l(Blend::Screen, 100.0, false)), [255, 255, 128, 255]);
        assert_eq!(at(l(Blend::Normal, 100.0, true)), [128, 128, 128, 255]);
        // On nothing at all, the color is the layer's own.
        let clear = RgbaImage::from_pixel(50, 50, Rgba([9, 9, 9, 0]));
        assert_eq!(on(clear, l(Blend::Multiply, 50.0, false)).get_pixel(25, 25).0, [255, 255, 0, 128]);
    }

    #[test]
    fn text_has_its_size_and_a_small_copy_looks_the_same() {
        let l = Layer::new(1, Kind::Text { text: "Hello\nthere".into(), high: 0.1 }, [0.5, 0.25], [0, 0, 0]);
        let ink = |w: u32, h: u32| {
            let i = on(white(w, h), l.clone());
            i.pixels().map(|p| 255.0 - p[0] as f64).sum::<f64>() / (w * h) as f64
        };
        let (big, small) = (ink(1600, 800), ink(400, 200));
        assert!(big > 1.0 && (big / small - 1.0).abs() < 0.1, "{big} {small}");
        let h = l.half();
        assert!((h[1] - 0.1).abs() < 1e-3 && h[0] > 0.05 && h[0] < 0.25, "{h:?}");
        assert!(l.hit([0.5, 0.25], 0.0) && !l.hit([0.9, 0.25], 0.0));
        for text in ["", "\n", " "] {
            on(white(20, 20), Layer::new(1, Kind::Text { text: text.into(), high: 0.5 }, [0.5, 0.5], RED));
        }
    }

    /// Big letters were left out of the saved picture, and shown before. This
    /// says they're there and where, not how sharp they are.
    #[test]
    fn big_text_is_saved_where_it_shows() {
        for (text, high, down) in [("WWWWWW", 0.9, 0.0), ("W", 1.5, 0.0), ("WWW\nWWW", 0.6, 0.3)] {
            let l = Layer::new(1, Kind::Text { text: text.into(), high }, [0.5, 0.025 + down], [0, 0, 0]);
            // In tenths of the width: how dark each is.
            let ink = |w: u32, h: u32| {
                let i = on(white(w, h), l.clone());
                let mut v = [0.0f64; 10];
                i.enumerate_pixels().for_each(|(x, _, p)| v[(x * 10 / w) as usize] += (255.0 - p[0] as f64) * 10.0 / (255 * w * h) as f64);
                v
            };
            let (shown, saved) = (ink(800, 40), ink(12_000, 600));
            assert!(shown.iter().sum::<f64>() > 0.5, "{text}: {shown:?}");
            assert!(shown.iter().zip(saved).all(|(a, b)| (a - b).abs() < 0.03), "{text}: {shown:?} {saved:?}");
        }
        let w = written(&"WWWWWWWWWW\n".repeat(50), 9000.0);
        assert!((90_000_000..110_000_000).contains(&w.ink.len()) && w.by < 0.5, "{} {}", w.ink.len(), w.by);
        assert!(written("W", f32::NAN).ink.is_empty());
    }

    #[test]
    fn text_that_comes_out_soft_is_known() {
        let l = |text: &str, high| Layer::new(1, Kind::Text { text: text.into(), high }, [0.5; 2], [0, 0, 0]);
        let soft = |l: Layer, long, after| soft_text(&[Arc::new(l)], long, after);
        // Letters up to 4000 pixels are as sharp as can be.
        assert!(!soft(l("W", 0.5), 7_900.0, 1.0));
        assert!(soft(l("W", 0.5), 16_000.0, 1.0));
        let long = "WWWWWWWWWW\n".repeat(50);
        assert!(soft(l(&long, 0.5), 7_900.0, 1.0), "much text has less room");
        assert!(!soft(l("W", 0.5), 16_000.0, 0.5), "made smaller afterwards");
        assert!(!soft(Layer { hidden: true, ..l("W", 0.5) }, 16_000.0, 1.0));
        assert!(!soft(Layer::new(1, Kind::Box { half: [0.5; 2], line: None }, [0.5; 2], [0; 3]), 16_000.0, 1.0));
    }

    #[test]
    fn a_picture_on_top_and_odd_values() {
        let small = RgbaImage::from_fn(40, 20, |x, _| if x < 20 { Rgba([255, 0, 0, 255]) } else { Rgba([0, 0, 255, 255]) });
        let kind = Kind::Picture { pixels: Shared(Arc::new(small)), wide: 0.4 };
        let mut l = Layer::new(1, kind, [0.5, 0.5], RED);
        let i = on(white(100, 100), l.clone());
        assert_eq!((i.get_pixel(35, 50).0, i.get_pixel(65, 50).0, i.get_pixel(50, 35).0), ([255, 0, 0, 255], [0, 0, 255, 255], [255; 4]));
        l.place.mirrored = true;
        assert_eq!(on(white(100, 100), l.clone()).get_pixel(35, 50).0, [0, 0, 255, 255]);
        for (scale, at, degrees) in [(0.0, [0.5; 2], 0.0), (f32::NAN, [0.5; 2], 0.0), (1e9, [0.5; 2], 1.0), (1.0, [f32::INFINITY, 0.0], 0.0), (1.0, [-5.0, 9.0], 0.0), (1e-9, [0.5; 2], 720.0)] {
            l.place = Place { at, scale, degrees, mirrored: false };
            on(white(30, 10), l.clone());
        }
        on(RgbaImage::new(0, 0), l);
    }
}
