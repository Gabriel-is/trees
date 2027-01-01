//! Pictures: opening, changing and saving them. The pixels stay as they were
//! opened; the changes are a small list next to them, so any can be taken back
//! until the picture is saved.

use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use image::codecs::gif::GifDecoder;
use image::codecs::{bmp::BmpEncoder, jpeg::JpegEncoder, png::{PngDecoder, PngEncoder}, webp::{WebPDecoder, WebPEncoder}};
use image::{imageops, AnimationDecoder, DynamicImage, ExtendedColorType, ImageFormat, ImageDecoder, ImageEncoder, ImageReader, Rgba, RgbaImage};

use crate::camera;
use crate::layers::{self, Layer};
use crate::tone::Tone;

/// Longest side a picture can be resized to, and the most pixels: resizing
/// needs several times that in memory.
pub const MAX_SIDE: u32 = 16_000;
const MAX_PIXELS: u64 = 100_000_000;
/// The most pixels opened (phones make 200 megapixels). A header can claim
/// any size, and memory that isn't there ends the whole program.
const MAX_OPEN: u64 = 210_000_000;
/// The most pixels between the two steps of a resize, which take 16 bytes each.
const MAX_BETWEEN: u64 = 150_000_000;

/// A picture as it was opened, the right way up.
#[derive(Clone)]
pub struct Opened {
    pub pixels: Arc<RgbaImage>,
    /// What its colors mean (wide-color phones and cameras).
    icc: Option<Vec<u8>>,
    /// What its camera wrote that can be kept.
    details: Vec<u8>,
    /// What else is in the file, and isn't in a saved one.
    left_out: Vec<&'static str>,
    /// More than one frame; only the first is here.
    pub moving: bool,
}

/// The biggest file that's read.
const MAX_FILE: u64 = 1 << 30;

/// The file as it is. This is the part that can take long (a sleeping
/// server, an online-only file).
pub fn read(path: &Path) -> Result<Vec<u8>> {
    let f = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    f.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE {
        bail!("the file is over 1 GB");
    }
    Ok(bytes)
}

pub fn decode(bytes: &[u8]) -> Result<Opened> {
    let mut decoder = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?.into_decoder().context("not a picture trees can open")?;
    let (w, h) = decoder.dimensions();
    if w as u64 * h as u64 > MAX_OPEN {
        bail!("it says it's {w} × {h}, and trees opens up to {} megapixels", MAX_OPEN / 1_000_000);
    }
    if w == 0 || h == 0 {
        bail!("it's empty");
    }
    let turned = decoder.orientation()?;
    // One for RGB only: the pixels are RGB from here on.
    let icc = decoder.icc_profile().ok().flatten().filter(|p| p.get(16..20) == Some(b"RGB "));
    let (exif, xmp) = (decoder.exif_metadata().ok().flatten(), decoder.xmp_metadata().ok().flatten());
    let details = exif.as_deref().and_then(camera::keep).unwrap_or_default();
    let left_out = camera::left_out(bytes, exif.as_deref(), xmp.as_deref());
    let mut img = DynamicImage::from_decoder(decoder).context("the picture is damaged")?;
    img.apply_orientation(turned);
    Ok(Opened { pixels: Arc::new(img.into_rgba8()), icc, details, left_out, moving: moves(bytes, w as u64 * h as u64) })
}

fn moves(bytes: &[u8], pixels: u64) -> bool {
    let read = || -> Option<bool> {
        let r = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
        let format = r.format()?;
        let data = r.into_inner();
        Some(match format {
            // Every frame is a whole picture in memory: a giant isn't tried.
            ImageFormat::Gif if pixels > 25_000_000 => true,
            ImageFormat::Gif => {
                let mut d = GifDecoder::new(data).ok()?;
                // A frame can claim a size of its own.
                d.set_limits(image::Limits::default()).ok()?;
                d.into_frames().take(2).filter(|f| f.is_ok()).count() > 1
            }
            ImageFormat::WebP => WebPDecoder::new(data).ok()?.has_animation(),
            ImageFormat::Png => PngDecoder::new(data).ok()?.is_apng().ok()?,
            _ => false,
        })
    };
    read().unwrap_or(false)
}

/// Everything changed about a picture. Applied in this order: drawn on, mirrored,
/// turned, straightened, cropped, resized, then light and color.
#[derive(Clone, Debug, PartialEq)]
pub struct Edit {
    mirrored: bool,
    /// Quarter turns to the right, 0 to 3.
    turns: u8,
    /// Degrees to the right, -45 to 45. Zoomed in so that no corner is empty.
    straighten: f32,
    /// Left, top, right and bottom as parts of the turned picture.
    crop: [f32; 4],
    size: Option<(u32, u32)>,
    pub tone: Tone,
    /// What's drawn on it, the lowest first. They lie on the picture as it
    /// was opened, so they turn and crop with it.
    pub layers: Vec<Arc<Layer>>,
}

const WHOLE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

impl Default for Edit {
    fn default() -> Self {
        Edit { mirrored: false, turns: 0, straighten: 0.0, crop: WHOLE, size: None, tone: Tone::default(), layers: Vec::new() }
    }
}

impl Edit {
    pub fn turn_right(&mut self) {
        self.turns = (self.turns + 1) % 4;
        let [l, t, r, b] = self.crop;
        self.crop = [1.0 - b, l, 1.0 - t, r];
        self.size = self.size.map(|(w, h)| (h, w));
    }

    pub fn turn_left(&mut self) {
        (0..3).for_each(|_| self.turn_right());
    }

    /// Left and right change places, as the picture is now.
    pub fn flip_across(&mut self) {
        // Mirroring comes first in the order, which turns the turns around.
        self.mirrored = !self.mirrored;
        self.turns = (4 - self.turns) % 4;
        self.straighten = -self.straighten;
        let [l, t, r, b] = self.crop;
        self.crop = [1.0 - r, t, 1.0 - l, b];
    }

    /// Top and bottom change places.
    pub fn flip_down(&mut self) {
        self.flip_across();
        self.turn_right();
        self.turn_right();
    }

    pub fn straighten(&mut self, degrees: f32) {
        self.straighten = if degrees.is_finite() { degrees.clamp(-45.0, 45.0) } else { 0.0 };
    }

    pub fn straightened_by(&self) -> f32 {
        self.straighten
    }

    pub fn cropped(&self) -> [f32; 4] {
        self.crop
    }

    /// Comes out in the size the other one was given.
    pub fn sized_like(&mut self, other: &Edit) {
        self.size = other.size;
    }

    pub fn uncrop(&mut self) {
        self.crop = WHOLE;
        self.size = None;
    }

    /// Parts of the whole turned picture (not of the last crop).
    pub fn crop(&mut self, [l, t, r, b]: [f32; 4]) -> Result<()> {
        if ![l, t, r, b].iter().all(|v| (0.0..=1.0).contains(v)) || l >= r || t >= b {
            bail!("the crop has to be inside the picture");
        }
        if self.crop != [l, t, r, b] {
            self.crop = [l, t, r, b];
            self.size = None; // it was for the old shape
        }
        Ok(())
    }

    pub fn resize(&mut self, size: Option<(u32, u32)>) -> Result<()> {
        if size.is_some_and(|(w, h)| w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE) {
            bail!("each side has to be 1 to {MAX_SIDE} pixels");
        }
        if size.is_some_and(|(w, h)| w as u64 * h as u64 > MAX_PIXELS) {
            bail!("that's over {} megapixels", MAX_PIXELS / 1_000_000);
        }
        self.size = size;
        Ok(())
    }

    pub fn layer(&mut self, id: u64, f: impl FnOnce(&mut Layer)) {
        if let Some(l) = self.layers.iter_mut().find(|l| l.id == id) {
            f(Arc::make_mut(l));
        }
    }

    fn turned(&self, (w, h): (u32, u32)) -> (u32, u32) {
        if self.turns % 2 == 1 { (h, w) } else { (w, h) }
    }

    /// From a part of the picture as it comes out (0 to 1) to the place on it
    /// as it was opened, in parts of its longest side.
    pub fn to_source(&self, whole: (u32, u32), [x, y]: [f32; 2]) -> [f32; 2] {
        let turned = self.turned(whole);
        let (l, t, cw, ch) = self.crop_pixels(turned);
        let (mut x, mut y) = (l as f32 + x * cw as f32, t as f32 + y * ch as f32);
        if self.straighten != 0.0 {
            let (sin, cos, zoom) = tilt(turned, self.straighten);
            let (mx, my) = (turned.0 as f32 / 2.0, turned.1 as f32 / 2.0);
            let (dx, dy) = ((x - mx) / zoom, (y - my) / zoom);
            (x, y) = (dx * cos + dy * sin + mx, dy * cos - dx * sin + my);
        }
        let (w, h) = (whole.0 as f32, whole.1 as f32);
        (x, y) = match self.turns {
            1 => (y, h - x),
            2 => (w - x, h - y),
            3 => (w - y, x),
            _ => (x, y),
        };
        let long = w.max(h).max(1.0);
        [if self.mirrored { w - x } else { x } / long, y / long]
    }

    /// The other way around.
    pub fn to_shown(&self, whole: (u32, u32), [x, y]: [f32; 2]) -> [f32; 2] {
        let (w, h) = (whole.0 as f32, whole.1 as f32);
        let long = w.max(h).max(1.0);
        let (x, y) = (if self.mirrored { w - x * long } else { x * long }, y * long);
        let (mut x, mut y) = match self.turns {
            1 => (h - y, x),
            2 => (w - x, h - y),
            3 => (y, w - x),
            _ => (x, y),
        };
        let turned = self.turned(whole);
        if self.straighten != 0.0 {
            let (sin, cos, zoom) = tilt(turned, self.straighten);
            let (mx, my) = (turned.0 as f32 / 2.0, turned.1 as f32 / 2.0);
            let (dx, dy) = (x - mx, y - my);
            (x, y) = ((dx * cos - dy * sin) * zoom + mx, (dx * sin + dy * cos) * zoom + my);
        }
        let (l, t, cw, ch) = self.crop_pixels(turned);
        [(x - l as f32) / cw as f32, (y - t as f32) / ch as f32]
    }

    /// How a layer has to lie to be upright in what comes out: degrees to the
    /// right, and mirrored.
    pub fn upright(&self) -> (f32, bool) {
        let turned = self.turns as f32 * 90.0 + self.straighten;
        (if self.mirrored { turned } else { -turned }, self.mirrored)
    }

    /// Whether the chosen size can be made from a picture of this size.
    pub fn fits(&self, whole: (u32, u32)) -> Result<()> {
        let mut e = self.clone();
        e.size = None;
        if self.size.is_some_and(|(_, h)| e.size_of(whole).0 as u64 * h as u64 > MAX_BETWEEN) {
            bail!("that's too big a change for a picture this size");
        }
        Ok(())
    }

    /// Left, top, width and height in pixels of the turned picture.
    fn crop_pixels(&self, (w, h): (u32, u32)) -> (u32, u32, u32, u32) {
        let side = |from: f32, to: f32, all: u32| {
            let a = ((from as f64 * all as f64).round() as u32).min(all.saturating_sub(1));
            let b = ((to as f64 * all as f64).round() as u32).clamp(a + 1, all.max(a + 1));
            (a, b - a)
        };
        let ((x, cw), (y, ch)) = (side(self.crop[0], self.crop[2], w), side(self.crop[1], self.crop[3], h));
        (x, y, cw, ch)
    }

    /// How big a picture of this size comes out.
    pub fn size_of(&self, (w, h): (u32, u32)) -> (u32, u32) {
        let turned = self.turned((w, h));
        let (_, _, cw, ch) = self.crop_pixels(turned);
        self.size.unwrap_or((cw, ch))
    }

    /// Whether text on it comes out softer than it shows while editing.
    pub fn soft_text(&self, (w, h): (u32, u32)) -> bool {
        let (_, _, cw, ch) = self.crop_pixels(self.turned((w, h)));
        let (to_w, to_h) = self.size_of((w, h));
        // The side that shrinks least shows it most.
        layers::soft_text(&self.layers, w.max(h) as f32, (to_w as f32 / cw as f32).max(to_h as f32 / ch as f32))
    }

    /// The picture with the changes. A smaller copy of it gives the same
    /// picture, smaller, if no size was chosen: for showing it while editing.
    pub fn apply(&self, pixels: &RgbaImage) -> RgbaImage {
        let mut img = self.place(pixels);
        let long = img.width().max(img.height()) as f32;
        self.tone.apply(&mut img, long);
        img
    }

    /// All but light and color.
    pub fn place(&self, pixels: &RgbaImage) -> RgbaImage {
        let mut drawn = None;
        if self.layers.iter().any(|l| !l.hidden) {
            let mut img = pixels.clone();
            layers::draw(&self.layers, &mut img);
            drawn = Some(img);
        }
        let pixels = drawn.as_ref().unwrap_or(pixels);
        let mut img = if self.mirrored { imageops::flip_horizontal(pixels) } else { pixels.clone() };
        img = match self.turns {
            1 => imageops::rotate90(&img),
            2 => imageops::rotate180(&img),
            3 => imageops::rotate270(&img),
            _ => img,
        };
        if self.straighten != 0.0 {
            img = straightened(&img, self.straighten);
        }
        if self.crop != WHOLE {
            let (x, y, w, h) = self.crop_pixels(img.dimensions());
            img = imageops::crop_imm(&img, x, y, w, h).to_image();
        }
        match self.size {
            Some((w, h)) if (w, h) != img.dimensions() => resized(&img, w, h),
            _ => img,
        }
    }
}

/// See-through pixels must not bleed their hidden color into the edges.
pub fn resized(img: &RgbaImage, w: u32, h: u32) -> RgbaImage {
    if img.pixels().all(|p| p[3] == 255) {
        return imageops::resize(img, w, h, imageops::FilterType::Lanczos3);
    }
    let mut pre = img.clone();
    for p in pre.pixels_mut() {
        let a = p[3] as u32;
        *p = Rgba([0, 1, 2, 3].map(|i| if i == 3 { a as u8 } else { ((p[i] as u32 * a + 127) / 255) as u8 }));
    }
    let mut out = imageops::resize(&pre, w, h, imageops::FilterType::Lanczos3);
    for p in out.pixels_mut() {
        let a = p[3] as u32;
        *p = Rgba([0, 1, 2, 3].map(|i| if i == 3 { a as u8 } else { (p[i] as u32 * 255 + a / 2).checked_div(a).unwrap_or(0).min(255) as u8 }));
    }
    out
}

/// Sine, cosine and how much bigger, to leave no corner empty.
fn tilt((w, h): (u32, u32), degrees: f32) -> (f32, f32, f32) {
    let (sin, cos) = degrees.to_radians().sin_cos();
    let (w, h) = (w.max(1) as f32, h.max(1) as f32);
    (sin, cos, cos + sin.abs() * (w / h).max(h / w))
}

/// Turned by a few degrees around the middle and zoomed in to fill the frame.
fn straightened(img: &RgbaImage, degrees: f32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return img.clone();
    }
    let (sin, cos, zoom) = tilt((w, h), degrees);
    let (fw, fh) = (w as f32, h as f32);
    let mut out = RgbaImage::new(w, h);
    crate::tone::each_row(&mut out, w as usize * 4, |y, row| {
        for (x, to) in row.chunks_exact_mut(4).enumerate() {
            let (dx, dy) = ((x as f32 + 0.5 - fw / 2.0) / zoom, (y as f32 + 0.5 - fh / 2.0) / zoom);
            let sx = (dx * cos + dy * sin + fw / 2.0 - 0.5).clamp(0.0, fw - 1.0);
            let sy = (dy * cos - dx * sin + fh / 2.0 - 0.5).clamp(0.0, fh - 1.0);
            to.copy_from_slice(&between(img, sx, sy).0);
        }
    });
    out
}

/// The color at a point between four pixels.
pub fn between(img: &RgbaImage, x: f32, y: f32) -> Rgba<u8> {
    let (x0, y0) = (x as u32, y as u32);
    let (x1, y1) = ((x0 + 1).min(img.width() - 1), (y0 + 1).min(img.height() - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let (mut sum, mut alpha) = ([0.0f32; 3], 0.0f32);
    for (px, py, part) in [(x0, y0, (1.0 - fx) * (1.0 - fy)), (x1, y0, fx * (1.0 - fy)), (x0, y1, (1.0 - fx) * fy), (x1, y1, fx * fy)] {
        let p = img.get_pixel(px, py);
        let a = p[3] as f32 * part;
        alpha += a;
        for i in 0..3 {
            sum[i] += p[i] as f32 * a;
        }
    }
    if alpha <= 0.0 {
        return Rgba([0; 4]);
    }
    Rgba([(sum[0] / alpha).round() as u8, (sum[1] / alpha).round() as u8, (sum[2] / alpha).round() as u8, alpha.round().min(255.0) as u8])
}

/// What was done, to take it back and do it again.
#[derive(Clone, Default)]
pub struct History {
    past: Vec<Edit>,
    now: Edit,
    future: Vec<Edit>,
}

impl History {
    pub fn now(&self) -> &Edit {
        &self.now
    }

    pub fn change(&mut self, edit: Edit) {
        if edit != self.now {
            self.past.push(std::mem::replace(&mut self.now, edit));
            self.future.clear();
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.past.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.future.is_empty()
    }

    pub fn undo(&mut self) -> bool {
        let Some(e) = self.past.pop() else { return false };
        self.future.push(std::mem::replace(&mut self.now, e));
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(e) = self.future.pop() else { return false };
        self.past.push(std::mem::replace(&mut self.now, e));
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// 1 to 100.
    Jpeg(u8),
    Png,
    /// Exact, like PNG, and usually smaller.
    WebP,
    Bmp,
}

impl Format {
    /// By the file's extension. None: trees can't save that kind.
    pub fn of(path: &Path) -> Option<Format> {
        Some(match path.extension()?.to_str()?.to_lowercase().as_str() {
            "jpg" | "jpeg" | "jpe" | "jfif" => Format::Jpeg(92),
            "png" => Format::Png,
            "webp" => Format::WebP,
            "bmp" => Format::Bmp,
            _ => return None,
        })
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::Jpeg(_) => "jpg",
            Format::Png => "png",
            Format::WebP => "webp",
            Format::Bmp => "bmp",
        }
    }

    pub fn keeps_see_through(self) -> bool {
        matches!(self, Format::Png | Format::WebP)
    }
}

impl Opened {
    /// What to tell somebody who saved over it is gone from the file.
    pub fn not_kept(&self, format: Format) -> Option<String> {
        let mut gone = self.left_out.clone();
        if format == Format::Bmp && !self.details.is_empty() && !gone.contains(&camera::DETAILS) {
            gone.insert(0, camera::DETAILS);
        }
        let (last, rest) = gone.split_last()?;
        let list = if rest.is_empty() { last.to_string() } else { format!("{} and {last}", rest.join(", ")) };
        Some(format!("Not kept: {list}."))
    }

    /// Something in it was blacked out, and the file saved over still says
    /// where it was taken. That may be the very thing they meant to hide.
    pub fn still_says_where(&self, edit: &Edit, format: Format) -> bool {
        format != Format::Bmp && camera::has_place(&self.details) && edit.layers.iter().any(|l| matches!(l.kind, layers::Kind::BlackOut { .. }))
    }
}

/// The finished file: pixels and what their colors mean. With `details` also
/// what the camera wrote, such as date and place. Never a thumbnail, which
/// would show the picture as it was.
pub fn encode(picture: &Opened, edit: &Edit, format: Format, details: bool) -> Result<Vec<u8>> {
    edit.fits(picture.pixels.dimensions())?;
    let img = edit.apply(&picture.pixels);
    let (w, h) = img.dimensions();
    let mut out = Cursor::new(Vec::new());
    let icc = picture.icc.clone();
    let exif = (details && !picture.details.is_empty()).then(|| picture.details.clone());
    if format.keeps_see_through() {
        let all = img.pixels().any(|p| p[3] < 255);
        let (bytes, color) = if all { (img.into_raw(), ExtendedColorType::Rgba8) } else { (on_white(&img), ExtendedColorType::Rgb8) };
        if format == Format::Png {
            let mut e = PngEncoder::new(&mut out);
            icc.map(|i| e.set_icc_profile(i)).transpose().ok();
            exif.map(|x| e.set_exif_metadata(x)).transpose()?;
            e.write_image(&bytes, w, h, color)?;
        } else {
            let mut e = WebPEncoder::new_lossless(&mut out);
            icc.map(|i| e.set_icc_profile(i)).transpose().ok();
            exif.map(|x| e.set_exif_metadata(x)).transpose()?;
            e.write_image(&bytes, w, h, color)?;
        }
        return Ok(out.into_inner());
    }
    let bytes = on_white(&img);
    match format {
        Format::Jpeg(quality) => {
            let mut e = JpegEncoder::new_with_quality(&mut out, quality.clamp(1, 100));
            icc.map(|i| e.set_icc_profile(i)).transpose().ok();
            exif.map(|x| e.set_exif_metadata(x)).transpose()?;
            e.write_image(&bytes, w, h, ExtendedColorType::Rgb8)?;
        }
        _ => BmpEncoder::new(&mut out).write_image(&bytes, w, h, ExtendedColorType::Rgb8)?,
    }
    Ok(out.into_inner())
}

fn on_white(img: &RgbaImage) -> Vec<u8> {
    img.pixels()
        .flat_map(|p| {
            let a = p[3] as u32;
            [0, 1, 2].map(|i| ((p[i] as u32 * a + 255 * (255 - a) + 127) / 255) as u8)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(path: &Path) -> Result<Opened> {
        decode(&read(path)?)
    }

    const R: Rgba<u8> = Rgba([255, 0, 0, 255]);
    const G: Rgba<u8> = Rgba([0, 255, 0, 255]);
    const B: Rgba<u8> = Rgba([0, 0, 255, 255]);

    /// Three wide, two high, with a red, a green and a blue corner.
    fn small() -> RgbaImage {
        let mut i = RgbaImage::from_pixel(3, 2, Rgba([9, 9, 9, 255]));
        i.put_pixel(0, 0, R);
        i.put_pixel(2, 0, G);
        i.put_pixel(0, 1, B);
        i
    }

    fn opened(pixels: RgbaImage) -> Opened {
        Opened { pixels: Arc::new(pixels), icc: None, details: Vec::new(), left_out: Vec::new(), moving: false }
    }

    #[test]
    fn every_mix_of_turns_and_flips_looks_like_doing_them_one_by_one() {
        // What's on screen after each step, against the steps done for real.
        for steps in 0..256u32 {
            let (mut e, mut img) = (Edit::default(), small());
            e.crop([0.0, 0.0, 2.0 / 3.0, 1.0]).unwrap();
            img = imageops::crop_imm(&img, 0, 0, 2, 2).to_image();
            for i in 0..4 {
                img = match (steps >> (i * 2)) & 3 {
                    0 => { e.turn_right(); imageops::rotate90(&img) }
                    1 => { e.turn_left(); imageops::rotate270(&img) }
                    2 => { e.flip_across(); imageops::flip_horizontal(&img) }
                    _ => { e.flip_down(); imageops::flip_vertical(&img) }
                };
            }
            assert_eq!(e.apply(&small()), img, "steps {steps:08b}");
            assert_eq!(e.size_of((3, 2)), img.dimensions());
        }
    }

    #[test]
    fn crops_and_sizes_are_checked_and_never_empty() {
        let mut e = Edit::default();
        for bad in [[0.5, 0.0, 0.5, 1.0], [-0.1, 0.0, 1.0, 1.0], [0.0, 0.0, f32::NAN, 1.0], [0.0, 0.6, 1.0, 0.4]] {
            assert!(e.crop(bad).is_err(), "{bad:?}");
        }
        e.crop([0.999, 0.999, 1.0, 1.0]).unwrap();
        assert_eq!(e.apply(&small()).dimensions(), (1, 1));
        assert!(e.resize(Some((16_000, 16_000))).is_err());
        assert!(e.resize(Some((0, 5))).is_err() && e.resize(Some((16_001, 5))).is_err());
        e.resize(Some((16_000, 5))).unwrap();
        e.resize(Some((7, 5))).unwrap();
        assert_eq!(e.apply(&small()).dimensions(), (7, 5));
        e.turn_right();
        assert_eq!(e.size_of((3, 2)), (5, 7));
    }

    #[test]
    fn straightening_leaves_no_empty_corner_and_turns_the_right_way() {
        let solid = RgbaImage::from_pixel(60, 20, R);
        for d in [-45.0, -7.5, 3.0, 45.0] {
            let mut e = Edit::default();
            e.straighten(d);
            assert!(e.apply(&solid).pixels().all(|p| *p == R), "{d}");
        }
        // A level line turned to the right goes down on the right.
        let line = RgbaImage::from_fn(101, 101, |_, y| if y < 50 { R } else { B });
        let mut e = Edit::default();
        e.straighten(20.0);
        let out = e.apply(&line);
        assert_eq!((*out.get_pixel(95, 55), *out.get_pixel(5, 45)), (R, B));
    }

    #[test]
    fn hidden_colors_dont_bleed_when_resizing() {
        let img = RgbaImage::from_fn(40, 40, |x, _| if x < 20 { R } else { Rgba([0, 255, 0, 0]) });
        let out = resized(&img, 13, 13);
        assert!(out.pixels().filter(|p| p[3] > 0).all(|p| p[1] == 0), "green came through");
    }

    #[test]
    fn saves_every_kind_and_opens_it_again() {
        let d = std::env::temp_dir().join(format!("trees-picture-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let mut see = RgbaImage::from_pixel(16, 8, R);
        see.put_pixel(0, 0, Rgba([0, 0, 0, 0]));
        let mut e = Edit::default();
        e.turn_right();
        for name in ["a.png", "a.webp", "a.bmp", "a.JPG"] {
            let p = d.join(name);
            let f = Format::of(&p).unwrap();
            std::fs::write(&p, encode(&opened(see.clone()), &e, f, false).unwrap()).unwrap();
            let back = open(&p).unwrap().pixels;
            assert_eq!(back.dimensions(), (8, 16), "{name}");
            // The corner was see-through: kept, or white.
            let corner = back.get_pixel(7, 0);
            assert_eq!(corner[3] == 0, f.keeps_see_through(), "{name}");
            if !f.keeps_see_through() {
                assert!(corner[1] > 90, "{name}: {corner:?}");
            }
        }
        assert!(Format::of(Path::new("a.gif")).is_none());
        std::fs::write(d.join("no.png"), "not a picture").unwrap();
        assert!(open(&d.join("no.png")).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_header_that_claims_a_giant_is_refused() {
        let d = std::env::temp_dir().join(format!("trees-picture-giant-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let crc = |b: &[u8]| !b.iter().fold(!0u32, |c, b| (0..8).fold(c ^ *b as u32, |c, _| if c & 1 == 1 { c >> 1 ^ 0xEDB8_8320 } else { c >> 1 }));
        let mut head = b"IHDR".to_vec();
        head.extend([1_000_000u32.to_be_bytes(), 1_000_000u32.to_be_bytes()].concat());
        head.extend([8, 6, 0, 0, 0]);
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0d".to_vec();
        png.extend(&head);
        png.extend(crc(&head).to_be_bytes());
        png.extend(b"\0\0\0\0IDAT");
        png.extend(crc(b"IDAT").to_be_bytes());
        let mut bmp = Vec::new();
        BmpEncoder::new(&mut bmp).write_image(&[0; 3], 1, 1, ExtendedColorType::Rgb8).unwrap();
        bmp[18..22].copy_from_slice(&60_000u32.to_le_bytes());
        bmp[22..26].copy_from_slice(&60_000u32.to_le_bytes());
        let mut gif = b"GIF89a\xff\xff\xff\xff\x80\0\0\0\0\0\xff\xff\xff".to_vec();
        gif.extend(b",\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;");
        for (name, bytes) in [("a.png", png), ("a.bmp", bmp), ("a.gif", gif)] {
            std::fs::write(d.join(name), bytes).unwrap();
            let e = open(&d.join(name)).err().expect(name).to_string();
            assert!(e.contains("megapixels"), "{name}: {e}");
        }
        // A small first frame, then one that claims 65535 × 65535.
        let mut gif = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff".to_vec();
        gif.extend(b",\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0");
        gif.extend(b",\0\0\0\0\xff\xff\xff\xff\0\x02\x02D\x01\0;");
        std::fs::write(d.join("b.gif"), gif).unwrap();
        assert_eq!(open(&d.join("b.gif")).unwrap().pixels.dimensions(), (1, 1));
        // A long strip made tall would need far more on the way than it ends with.
        let mut e = Edit::default();
        e.resize(Some((100, 16_000))).unwrap();
        assert!(e.fits((30_000, 3000)).is_err() && e.fits((3000, 3000)).is_ok());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A phone's picture lying on its side, in each kind of file that has
    /// room for what the camera wrote.
    #[test]
    fn what_the_camera_wrote_is_kept_only_when_asked() {
        use camera::tests::{from_a_phone, read};
        let wrote = from_a_phone(true);
        for format in [Format::Jpeg(92), Format::Png, Format::WebP] {
            // As the phone saved it: all of it, lying down.
            let phone = Opened { details: wrote.clone(), ..opened(small()) };
            let pic = decode(&encode(&phone, &Edit::default(), format, true).unwrap()).unwrap();
            assert_eq!(pic.pixels.dimensions(), (small().height(), small().width()), "turned upright");
            let now = encode(&pic, &Edit::default(), format, true).unwrap();
            assert!(!now.windows(11).any(|w| w == b"OLD PICTURE"));
            let again = decode(&now).unwrap();
            assert_eq!(again.pixels.dimensions(), pic.pixels.dimensions(), "not turned twice");
            assert_eq!(read(&again.details).len(), 7);
            only_known_parts(&now);
            let (notes, all) = ("Not kept: the camera maker's own notes.", "Not kept: its camera details (date, place) and the camera maker's own notes.");
            let mut edit = Edit::default();
            assert_eq!((pic.not_kept(format).as_deref(), pic.not_kept(Format::Bmp).as_deref()), (Some(notes), Some(all)));
            assert!(!pic.still_says_where(&edit, format), "nothing was hidden");
            edit.layers.push(Arc::new(Layer::new(1, layers::Kind::BlackOut { half: [0.1; 2] }, [0.5; 2], [0; 3])));
            assert!(pic.still_says_where(&edit, format) && !pic.still_says_where(&edit, Format::Bmp));
            let no_place = Opened { details: Vec::new(), ..opened(small()) };
            assert!(!no_place.still_says_where(&edit, format));
            // A copy may be for others: no place, no camera.
            let copy = encode(&pic, &Edit::default(), format, false).unwrap();
            only_known_parts(&copy);
            assert!(decode(&copy).unwrap().details.is_empty());
        }
    }

    /// Nothing but pixels, what their colors mean and one block of camera
    /// details: there's no other place where the old picture could be.
    fn only_known_parts(file: &[u8]) {
        let be = |b: &[u8]| b.iter().fold(0, |n, b| n << 8 | *b as usize);
        let mut parts: Vec<String> = Vec::new();
        let mut at;
        if file.starts_with(b"\x89PNG") {
            at = 8;
            while at < file.len() {
                parts.push(String::from_utf8_lossy(&file[at + 4..at + 8]).into());
                at += be(&file[at..at + 4]) + 12;
            }
            parts.retain(|p| !["IHDR", "iCCP", "IDAT", "IEND"].contains(&&p[..]));
        } else if file.starts_with(b"RIFF") {
            at = 12;
            while at < file.len() {
                parts.push(String::from_utf8_lossy(&file[at..at + 4]).into());
                at += (u32::from_le_bytes(file[at + 4..at + 8].try_into().unwrap()) as usize).next_multiple_of(2) + 8;
            }
            parts.retain(|p| !["VP8X", "VP8L", "ICCP"].contains(&&p[..]));
        } else {
            at = 2;
            // Up to the pixels, which end the file.
            while file[at + 1] != 0xDA {
                let long = be(&file[at + 2..at + 4]);
                match file[at + 1] {
                    0xDB | 0xC0 | 0xC4 | 0xE0 => {}
                    0xE1 if file[at + 4..].starts_with(b"Exif\0\0") => parts.push("eXIf".into()),
                    0xE2 if file[at + 4..].starts_with(b"ICC_PROFILE\0") => {}
                    m => parts.push(format!("{m:x}")),
                }
                at += long + 2;
            }
            let ends = file[at..].windows(2).position(|w| w == [0xFF, 0xD9]).unwrap();
            assert_eq!(at + ends + 2, file.len());
        }
        assert_eq!(at.min(file.len()), at, "whole parts");
        assert!(parts.len() <= 1 && parts.iter().all(|p| p.eq_ignore_ascii_case("exif")), "{parts:?}");
    }

    #[test]
    fn color_meaning_is_kept() {
        let mut icc = vec![0u8; 200];
        icc[16..20].copy_from_slice(b"RGB ");
        let pic = Opened { icc: Some(icc.clone()), ..opened(small()) };
        let d = std::env::temp_dir().join(format!("trees-picture-icc-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        for name in ["a.png", "a.webp", "a.jpg"] {
            let p = d.join(name);
            std::fs::write(&p, encode(&pic, &Edit::default(), Format::of(&p).unwrap(), false).unwrap()).unwrap();
            assert_eq!(open(&p).unwrap().icc.as_deref(), Some(&icc[..]), "{name}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn soft_text_counts_at_the_size_that_is_saved() {
        let text = |high| Layer::new(1, layers::Kind::Text { text: "W".into(), high }, [0.5; 2], [0; 3]);
        let mut e = Edit::default();
        e.layers.push(std::sync::Arc::new(text(0.5)));
        assert!(e.soft_text((12_000, 600)) && e.soft_text((600, 12_000)) && !e.soft_text((6_000, 300)));
        e.turn_right();
        assert!(e.soft_text((12_000, 600)));
        e.resize(Some((300, 6_000))).unwrap();
        assert!(!e.soft_text((12_000, 600)), "made smaller, it's sharp");
        e.resize(Some((300, 12_000))).unwrap();
        assert!(e.soft_text((12_000, 600)), "one side isn't smaller");
    }

    #[test]
    fn changes_are_taken_back_and_done_again() {
        let mut h = History::default();
        let mut e = h.now().clone();
        e.turn_right();
        h.change(e.clone());
        h.change(e.clone()); // nothing new
        assert!(h.undo() && *h.now() == Edit::default() && !h.undo());
        assert!(h.redo() && *h.now() == e && !h.redo());
        h.undo();
        e.flip_down();
        h.change(e);
        assert!(!h.redo(), "a new change ends the old future");
    }
}
