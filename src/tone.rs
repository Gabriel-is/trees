//! Light and color of a picture (`picture.rs`): a handful of sliders, each 0
//! when it does nothing. Worked out per pixel, so a smaller copy of a picture
//! looks the same as the full one.

use std::sync::OnceLock;

use image::RgbaImage;
use rayon::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Slider {
    Exposure,
    Brightness,
    Contrast,
    Highlights,
    Shadows,
    Blacks,
    Whites,
    Saturation,
    Warmth,
    Tint,
    Sepia,
    Sharpen,
    Blur,
    Vignette,
}

use Slider::*;

pub const SLIDERS: [Slider; 14] = [Exposure, Brightness, Contrast, Highlights, Shadows, Blacks, Whites, Saturation, Warmth, Tint, Sepia, Sharpen, Blur, Vignette];

impl Slider {
    /// Also its name for agents.
    pub fn id(self) -> &'static str {
        match self {
            Exposure => "exposure",
            Brightness => "brightness",
            Contrast => "contrast",
            Highlights => "highlights",
            Shadows => "shadows",
            Blacks => "blacks",
            Whites => "whites",
            Saturation => "saturation",
            Warmth => "warmth",
            Tint => "tint",
            Sepia => "sepia",
            Sharpen => "sharpen",
            Blur => "blur",
            Vignette => "vignette",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Exposure => "Exposure",
            Brightness => "Brightness",
            Contrast => "Contrast",
            Highlights => "Highlights",
            Shadows => "Shadows",
            Blacks => "Blacks",
            Whites => "Whites",
            Saturation => "Saturation",
            Warmth => "Warmth",
            Tint => "Tint",
            Sepia => "Sepia",
            Sharpen => "Sharpen",
            Blur => "Blur",
            Vignette => "Vignette",
        }
    }

    /// 100 is the most; those that only go one way start at 0.
    pub fn least(self) -> f32 {
        if matches!(self, Sepia | Sharpen | Blur) { 0.0 } else { -100.0 }
    }
}

/// Every slider, -100 to 100.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tone([f32; SLIDERS.len()]);

impl Tone {
    pub fn get(&self, s: Slider) -> f32 {
        self.0[s as usize]
    }

    pub fn set(&mut self, s: Slider, v: f32) {
        // Whole steps: what the slider shows is what it does.
        self.0[s as usize] = if v.is_finite() { v.round().clamp(s.least(), 100.0) + 0.0 } else { 0.0 };
    }

    fn part(&self, s: Slider) -> f32 {
        self.get(s) / 100.0
    }

    /// `long`: the longest side of the whole picture, which sets how far blur
    /// and sharpen reach.
    pub fn apply(&self, img: &mut RgbaImage, long: f32) {
        if *self == Tone::default() || img.is_empty() {
            return;
        }
        if self.get(Blur) > 0.0 {
            *img = blurred(std::mem::take(img), self.part(Blur).powi(2) * long * 0.02);
        }
        if self.get(Sharpen) > 0.0 {
            sharpen(img, self.part(Sharpen) * 1.5, (long * 0.0005).max(0.6));
        }
        let only_blur = { let mut t = *self; t.set(Blur, 0.0); t.set(Sharpen, 0.0); t == Tone::default() };
        if only_blur {
            return;
        }
        let curves = [0, 1, 2].map(|c| self.channel(c));
        let (shadows, highlights) = (self.part(Shadows), self.part(Highlights));
        let (sat, sepia, vignette) = (1.0 + self.part(Saturation), self.part(Sepia), self.part(Vignette));
        let (w, h) = (img.width() as usize, img.height() as f32);
        let wide = w as f32;
        each_row(img, w * 4, |y, row| {
            let dy = (y as f32 + 0.5) / h * 2.0 - 1.0;
            for (x, p) in row.chunks_exact_mut(4).enumerate() {
                let mut c = [curves[0][p[0] as usize], curves[1][p[1] as usize], curves[2][p[2] as usize]];
                if shadows != 0.0 || highlights != 0.0 {
                    let l = luma(c).min(1.0);
                    if l > 0.0 {
                        let by = range(l, shadows, highlights) / l;
                        c = c.map(|v| v * by);
                    }
                }
                let l = luma(c);
                c = c.map(|v| l + (v - l) * sat);
                if sepia > 0.0 {
                    let l = l.clamp(0.0, 1.0);
                    let brown = [l.powf(0.8), l, l.powf(1.3)];
                    c = [0, 1, 2].map(|i| c[i] + (brown[i] - c[i]) * sepia);
                }
                if vignette != 0.0 {
                    let dx = (x as f32 + 0.5) / wide * 2.0 - 1.0;
                    let far = (((dx * dx + dy * dy) / 2.0 - 0.15) / 0.85).clamp(0.0, 1.0);
                    let by = far * far.sqrt() * vignette.abs();
                    // Up is darker edges, as in most editors' vignette.
                    c = c.map(|v| if vignette > 0.0 { v * (1.0 - by) } else { v + (1.0 - v) * by });
                }
                for i in 0..3 {
                    p[i] = (c[i].clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
        });
    }

    /// What one color channel does to each of its 256 values.
    fn channel(&self, c: usize) -> [f32; 256] {
        let (warm, tint) = (self.part(Warmth) * 0.3, self.part(Tint) * 0.2);
        // Warmer: more red and less blue. Tint: from green to magenta.
        let gain = 2f32.powf(self.part(Exposure) * 2.0 + [warm + tint * 0.5, -tint, -warm + tint * 0.5][c]);
        // Blacks up lifts the darkest, down sinks them; whites the same above.
        let (low, high) = (-self.part(Blacks) * 0.25, 1.0 - self.part(Whites) * 0.25);
        let gamma = 2f32.powf(-self.part(Brightness));
        let contrast = self.part(Contrast);
        std::array::from_fn(|i| {
            let v = to_srgb((to_linear(i as f32 / 255.0) * gain).min(1.0));
            let v = ((v - low) / (high - low)).clamp(0.0, 1.0).powf(gamma);
            if contrast >= 0.0 {
                // Toward an S that keeps black, white and the middle.
                let s = v * v * (3.0 - 2.0 * v);
                let s = s + (s * s * (3.0 - 2.0 * s) - s) * contrast;
                v + (s - v) * contrast
            } else {
                0.5 + (v - 0.5) * (1.0 + contrast * 0.8)
            }
        })
    }

    /// The picture's own darkest and lightest made black and white, and its
    /// middle brought nearer to the middle.
    pub fn auto(&self, img: &RgbaImage) -> Tone {
        let mut seen = [0u64; 256];
        for p in img.pixels().filter(|p| p[3] > 0) {
            seen[(luma([p[0] as f32, p[1] as f32, p[2] as f32]).round() as usize).min(255)] += 1;
        }
        let all: u64 = seen.iter().sum();
        let at = |part: f64| {
            let (mut sum, want) = (0, (all as f64 * part) as u64);
            seen.iter().position(|n| { sum += n; sum > want }).unwrap_or(255) as f32 / 255.0
        };
        let (low, mid, high) = (at(0.005), at(0.5), at(0.995));
        let mut t = *self;
        for s in [Exposure, Brightness, Contrast, Highlights, Shadows, Blacks, Whites] {
            t.set(s, 0.0);
        }
        // One flat color: nothing to go by.
        if all == 0 || high - low < 0.05 {
            return t;
        }
        // Whites reach only so far; a darker picture gets more light first
        // (two stops at most).
        let light = if high < 0.75 { (to_linear(0.76) / to_linear(high)).log2().min(2.0) } else { 0.0 };
        t.set(Exposure, light * 50.0);
        let [low, mid, high] = [low, mid, high].map(|v| to_srgb((to_linear(v) * 2f32.powf(light)).min(1.0)));
        t.set(Blacks, -low / 0.25 * 100.0);
        t.set(Whites, (1.0 - high) / 0.25 * 100.0);
        let low = low.min(0.25);
        let high = high.max(0.75);
        let mid = ((mid - low) / (high - low)).clamp(0.05, 0.95);
        // Halfway there: a night picture stays a night picture.
        t.set(Brightness, (-(0.5f32.ln() / mid.ln()).log2() * 50.0).clamp(-40.0, 40.0));
        t
    }
}

fn luma(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

fn to_linear(v: f32) -> f32 {
    if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
}

fn to_srgb(v: f32) -> f32 {
    if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
}

/// Lightens or darkens only the dark or the light part. Never turns the
/// order of two brightnesses around.
fn range(l: f32, shadows: f32, highlights: f32) -> f32 {
    l + 0.9 * l * (1.0 - l) * (shadows * (1.0 - l) + highlights * l)
}

/// Does something to every row (or group of `len` bytes), on the threads
/// kept for pictures: a disk scan fills the shared ones for minutes. Small
/// pictures are done at once, where it's called.
pub fn each_row(data: &mut [u8], len: usize, f: impl Fn(usize, &mut [u8]) + Sync) {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    if data.len() > 2_000_000 {
        let pool = POOL.get_or_init(|| {
            let n = std::thread::available_parallelism().map_or(4, |n| n.get() / 2).clamp(2, 8);
            rayon::ThreadPoolBuilder::new().num_threads(n).thread_name(|i| format!("picture-{i}")).build().ok()
        });
        if let Some(pool) = pool {
            return pool.install(|| data.par_chunks_mut(len).enumerate().for_each(|(i, r)| f(i, r)));
        }
    }
    data.chunks_mut(len).enumerate().for_each(|(i, r)| f(i, r));
}

/// Blurred evenly in all directions. See-through pixels don't bleed their
/// hidden color.
fn blurred(mut out: RgbaImage, sigma: f32) -> RgbaImage {
    let (w, h) = (out.width() as usize, out.height() as usize);
    if sigma < 0.1 {
        return out;
    }
    each_row(&mut out, w * 4, |_, row| {
        let mut line: Vec<[f32; 4]> = row.chunks_exact(4).map(|p| {
            let a = p[3] as f32 / 255.0;
            [p[0] as f32 * a, p[1] as f32 * a, p[2] as f32 * a, p[3] as f32]
        }).collect();
        blur_line(&mut line, sigma);
        put(row, &line);
    });
    // The columns are rows of the picture turned on its side.
    let mut side = on_side(&out, w, h);
    drop(out);
    each_row(&mut side, h * 4, |_, row| {
        let mut line: Vec<[f32; 4]> = row.chunks_exact(4).map(|p| [p[0], p[1], p[2], p[3]].map(f32::from)).collect();
        blur_line(&mut line, sigma);
        for p in &mut line {
            let by = if p[3] > 0.0 { 255.0 / p[3] } else { 0.0 };
            *p = [p[0] * by, p[1] * by, p[2] * by, p[3]];
        }
        put(row, &line);
    });
    RgbaImage::from_raw(w as u32, h as u32, on_side(&side, h, w)).expect("the same size")
}

fn put(row: &mut [u8], line: &[[f32; 4]]) {
    for (to, p) in row.chunks_exact_mut(4).zip(line) {
        to.copy_from_slice(&p.map(|v| v.round().clamp(0.0, 255.0) as u8));
    }
}

/// Rows become columns.
fn on_side(from: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut to = vec![0; from.len()];
    // Some columns at a time: neighbors share what's read from memory.
    each_row(&mut to, h * 4 * 16, |i, rows| {
        for y in 0..h {
            for (k, row) in rows.chunks_exact_mut(h * 4).enumerate() {
                let at = (y * w + i * 16 + k) * 4;
                row[y * 4..y * 4 + 4].copy_from_slice(&from[at..at + 4]);
            }
        }
    });
    to
}

fn blur_line(line: &mut Vec<[f32; 4]>, sigma: f32) {
    let last = line.len() as isize - 1;
    let at = |l: &[[f32; 4]], i: isize| l[i.clamp(0, last) as usize];
    if sigma < 3.0 {
        let reach = (sigma * 3.0).ceil() as isize;
        let part: Vec<f32> = (-reach..=reach).map(|i| (-((i * i) as f32) / (2.0 * sigma * sigma)).exp()).collect();
        let all: f32 = part.iter().sum();
        *line = (0..line.len() as isize).map(|x| {
            let mut sum = [0.0; 4];
            for (k, by) in part.iter().enumerate() {
                let p = at(line, x + k as isize - reach);
                (0..4).for_each(|c| sum[c] += p[c] * by);
            }
            sum.map(|v| v / all)
        }).collect();
        return;
    }
    // Three even averages in a row are as good as the real curve, and take
    // the same time for any reach. The outermost pixels count in part.
    let reach = ((4.0 * sigma * sigma + 1.0).sqrt() - 1.0) / 2.0;
    let (whole, rest) = (reach.floor() as isize, reach.fract() as f64);
    let all = 2.0 * reach as f64 + 1.0;
    for _ in 0..3 {
        let mut sum = [0.0f64; 4];
        for i in -whole..=whole {
            let p = at(line, i);
            (0..4).for_each(|c| sum[c] += p[c] as f64);
        }
        *line = (0..line.len() as isize).map(|x| {
            let (l, r) = (at(line, x - whole - 1), at(line, x + whole + 1));
            let out = [0, 1, 2, 3].map(|c| ((sum[c] + (l[c] + r[c]) as f64 * rest) / all) as f32);
            let gone = at(line, x - whole);
            (0..4).for_each(|c| sum[c] += (r[c] - gone[c]) as f64);
            out
        }).collect();
    }
}

fn sharpen(img: &mut RgbaImage, by: f32, sigma: f32) {
    let soft = blurred(img.clone(), sigma);
    let len = img.width() as usize * 4;
    each_row(img, len, |y, row| {
        for (p, s) in row.chunks_exact_mut(4).zip(soft.as_raw()[y * len..].chunks_exact(4)) {
            if s[3] > 0 {
                for i in 0..3 {
                    p[i] = (p[i] as f32 + (p[i] as f32 - s[i] as f32) * by).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{imageops, Rgba};

    fn on(t: &Tone, i: &mut RgbaImage) {
        let long = i.width().max(i.height()) as f32;
        t.apply(i, long);
    }

    fn ramp() -> RgbaImage {
        RgbaImage::from_fn(256, 4, |x, _| Rgba([x as u8, x as u8, x as u8, 255]))
    }

    fn with(s: Slider, v: f32) -> RgbaImage {
        let (mut t, mut i) = (Tone::default(), ramp());
        t.set(s, v);
        on(&t, &mut i);
        i
    }

    #[test]
    fn nothing_set_changes_nothing() {
        let mut i = ramp();
        on(&Tone::default(), &mut i);
        assert_eq!(i, ramp());
        // And through all of the math, with one thing that does nothing here.
        let out = with(Saturation, 50.0);
        assert!(out.pixels().zip(ramp().pixels()).all(|(a, b)| a[0].abs_diff(b[0]) <= 1));
    }

    #[test]
    fn a_lighter_gray_never_ends_up_darker() {
        for s in SLIDERS {
            if matches!(s, Blur | Sharpen | Vignette) {
                continue;
            }
            for v in [-100.0, -40.0, 40.0, 100.0] {
                let out = with(s, v);
                let row: Vec<f32> = (0..256).map(|x| { let p = out.get_pixel(x, 0); luma([p[0] as f32, p[1] as f32, p[2] as f32]) }).collect();
                assert!(row.windows(2).all(|w| w[1] >= w[0] - 0.8), "{s:?} {v}");
            }
        }
        for sh in [-1.0, 0.0, 1.0] {
            for hl in [-1.0, 0.0, 1.0] {
                let r: Vec<f32> = (0..=1000).map(|i| range(i as f32 / 1000.0, sh, hl)).collect();
                assert!(r.windows(2).all(|w| w[1] >= w[0] - 1e-6), "{sh} {hl}");
            }
        }
    }

    #[test]
    fn each_slider_goes_the_way_it_says() {
        let at = |i: &RgbaImage, x| i.get_pixel(x, 0).0;
        for s in [Exposure, Brightness, Highlights, Shadows, Blacks, Whites] {
            let sum = |v| with(s, v).pixels().map(|p| p[1] as u64).sum::<u64>();
            assert!(sum(-60.0) < sum(0.0) && sum(0.0) < sum(60.0), "{s:?}");
        }
        let c = with(Contrast, 60.0);
        assert!(at(&c, 64)[0] < 64 && at(&c, 192)[0] > 192 && at(&c, 128)[0].abs_diff(128) < 3);
        let w = at(&with(Warmth, 60.0), 128);
        assert!(w[0] > w[1] && w[1] > w[2]);
        let t = at(&with(Tint, 60.0), 128);
        assert!(t[1] < t[0] && t[1] < t[2]);
        let s = at(&with(Sepia, 100.0), 128);
        assert!(s[0] > s[1] && s[1] > s[2]);
        let mut red = RgbaImage::from_pixel(4, 4, Rgba([200, 40, 40, 255]));
        let mut gray = Tone::default();
        gray.set(Saturation, -100.0);
        on(&gray, &mut red);
        let p = red.get_pixel(0, 0);
        assert!(p[0] == p[1] && p[1] == p[2], "{p:?}");
        let v = { let mut i = RgbaImage::from_pixel(60, 40, Rgba([128; 4])); let mut t = Tone::default(); t.set(Vignette, 80.0); on(&t, &mut i); i };
        assert!(v.get_pixel(0, 0)[0] < 60 && v.get_pixel(30, 20)[0] == 128 && v.get_pixel(0, 0)[3] == 128);
    }

    #[test]
    fn blur_and_sharpen_keep_see_through_edges_clean() {
        let edge = RgbaImage::from_fn(200, 50, |x, _| if x < 100 { Rgba([200, 0, 0, 255]) } else { Rgba([0, 255, 0, 0]) });
        for s in [Blur, Sharpen] {
            let (mut t, mut i) = (Tone::default(), edge.clone());
            t.set(s, 100.0);
            on(&t, &mut i);
            assert!(i.pixels().filter(|p| p[3] > 8).all(|p| p[1] < 20), "{s:?}: green came through");
        }
        let mut soft = RgbaImage::from_fn(400, 20, |x, _| Rgba([if x < 200 { 90 } else { 160 }, 0, 0, 255]));
        let mut t = Tone::default();
        t.set(Sharpen, 100.0);
        on(&t, &mut soft);
        assert!(soft.get_pixel(199, 10)[0] < 90 && soft.get_pixel(200, 10)[0] > 160);
    }

    #[test]
    fn auto_stretches_a_dull_picture_and_leaves_a_flat_one() {
        let dull = RgbaImage::from_fn(200, 10, |x, _| { let v = 60 + (x / 2) as u8; Rgba([v, v, v, 255]) });
        let mut out = dull.clone();
        on(&Tone::default().auto(&dull), &mut out);
        let (lo, hi) = (out.pixels().map(|p| p[0]).min().unwrap(), out.pixels().map(|p| p[0]).max().unwrap());
        assert!(lo < 25 && hi > 225, "{lo} {hi}");
        assert_eq!(Tone::default().auto(&RgbaImage::from_pixel(9, 9, Rgba([40, 40, 40, 255]))), Tone::default());
        assert_eq!(Tone::default().auto(&RgbaImage::new(5, 5)), Tone::default());
    }

    #[test]
    fn a_smaller_copy_looks_the_same() {
        let big = RgbaImage::from_fn(1200, 800, |x, y| Rgba([(x / 5) as u8, (y / 4) as u8, 120, 255]));
        let mut t = Tone::default();
        for (s, v) in [(Exposure, 20.0), (Contrast, 40.0), (Shadows, 50.0), (Vignette, 60.0), (Blur, 50.0), (Warmth, 30.0)] {
            t.set(s, v);
        }
        let mut small = imageops::thumbnail(&big, 300, 200);
        let mut full = big;
        on(&t, &mut full);
        on(&t, &mut small);
        let full = imageops::thumbnail(&full, 300, 200);
        let off = full.pixels().zip(small.pixels()).map(|(a, b)| (0..3).map(|i| a[i].abs_diff(b[i])).max().unwrap()).max().unwrap();
        assert!(off <= 6, "{off}");
    }

    #[test]
    fn blur_spreads_as_far_as_asked_and_keeps_the_light() {
        for sigma in [0.5, 1.0, 2.9, 3.1, 7.5, 20.0] {
            let mut line = vec![[0.0f32; 4]; 301];
            line[150] = [1000.0; 4];
            blur_line(&mut line, sigma);
            let all: f32 = line.iter().map(|p| p[0]).sum();
            let wide = (line.iter().enumerate().map(|(i, p)| p[0] * (i as f32 - 150.0).powi(2)).sum::<f32>() / all).sqrt();
            assert!((all - 1000.0).abs() < 1.0 && (wide / sigma - 1.0).abs() < 0.08, "{sigma}: {all} {wide}");
            assert!(line.iter().zip(line.iter().rev()).all(|(a, b)| (a[0] - b[0]).abs() < 0.01), "{sigma}: leans");
        }
        // Narrower than the reach, and a single pixel.
        for (w, h) in [(1, 1), (1, 40), (40, 1), (17, 33)] {
            let flat = RgbaImage::from_pixel(w, h, Rgba([10, 200, 90, 255]));
            assert_eq!(blurred(flat.clone(), 50.0), flat, "{w} x {h}");
            assert_eq!(blurred(flat.clone(), 1.0), flat, "{w} x {h}");
        }
    }

    /// `cargo test --release bench_tone -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_tone() {
        for (w, h) in [(1400, 933), (4096, 2730), (6000, 4000)] {
            let img = RgbaImage::from_fn(w, h, |x, y| Rgba([(x % 251) as u8, (y % 241) as u8, 99, 255]));
            for (s, v) in [(Warmth, 40.0), (Shadows, 50.0), (Sepia, 60.0), (Sharpen, 50.0), (Blur, 50.0)] {
                let (mut t, mut i) = (Tone::default(), img.clone());
                t.set(s, v);
                let at = std::time::Instant::now();
                on(&t, &mut i);
                println!("{w} x {h} {s:?}: {:.0} ms", at.elapsed().as_secs_f64() * 1000.0);
            }
        }
    }
}
