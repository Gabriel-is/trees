//! Thumbnails, made on a few worker threads and uploaded as egui textures.
//!
//! Windows: Explorer's own thumbnails and icons (so PDFs, Office files,
//! fonts, apps... all look the way they do in Explorer). Elsewhere: images
//! decoded with the `image` crate and video frames from ffmpeg, if installed.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};

use crate::entries::{Kind, DECODABLE_IMAGE_EXT};

/// Thumbnails are made at this many pixels on their long side; tiles scale them.
pub const THUMB_PX: u32 = 256;
const WORKERS: usize = 4;
const MAX_TEXTURES: usize = 1500;

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    path: PathBuf,
    modified: Option<SystemTime>,
    /// Online only when asked for: once downloaded, it's a new thumbnail.
    cloud: bool,
}

struct Request {
    key: Key,
    kind: Kind,
    ext: String,
}

struct Done {
    key: Key,
    image: Option<ColorImage>,
    duration: Option<f64>,
}

struct Queue {
    items: Mutex<VecDeque<Request>>,
    cv: Condvar,
}

pub struct Thumbs {
    queue: Arc<Queue>,
    rx: Receiver<Done>,
    textures: HashMap<Key, Option<TextureHandle>>,
    durations: HashMap<PathBuf, f64>,
    pending: HashSet<Key>,
    /// Thumbnails that failed: how many tries so far, and when to try again.
    /// A failure is often passing (COM busy, a file still being written),
    /// so it gets a few more tries before the drawn icon sticks.
    failed: HashMap<Key, (u32, Instant)>,
    /// Use order, oldest first, for evicting textures.
    order: VecDeque<Key>,
    pub ffmpeg: Option<PathBuf>,
}

/// A worker always answers, also for a file it crashes on: else that one is
/// never asked for again, and there's a worker less for all the others.
fn answer(key: Key, work: impl FnOnce() -> (Option<ColorImage>, Option<f64>)) -> Done {
    let (image, duration) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_default();
    Done { key, image, duration }
}

/// How long to wait before try number `tries + 1` after `tries` failures;
/// None = stop trying (keep the drawn icon for the session).
pub fn retry_after(tries: u32) -> Option<Duration> {
    match tries {
        0 => Some(Duration::ZERO),
        1 => Some(Duration::from_secs(1)),
        2 => Some(Duration::from_secs(4)),
        3 => Some(Duration::from_secs(15)),
        _ => None,
    }
}

impl Thumbs {
    pub fn new(ctx: &egui::Context) -> Thumbs {
        let queue = Arc::new(Queue { items: Mutex::new(VecDeque::new()), cv: Condvar::new() });
        let (tx, rx) = channel();
        let ffmpeg = find_ffmpeg();
        for i in 0..WORKERS {
            let q = queue.clone();
            let tx: Sender<Done> = tx.clone();
            let ctx = ctx.clone();
            let ff = ffmpeg.clone();
            std::thread::Builder::new()
                .name(format!("trees-thumb-{i}"))
                .spawn(move || {
                    crate::shell::init_thread();
                    loop {
                        let req = {
                            let mut items = q.items.lock().unwrap();
                            loop {
                                // Newest requests first: what's on screen now.
                                if let Some(r) = items.pop_back() {
                                    break r;
                                }
                                items = q.cv.wait(items).unwrap();
                            }
                        };
                        let done = answer(req.key.clone(), || {
                            // Reading an online-only file would download it.
                            let cloud = crate::cloud::online_only(&req.key.path);
                            let image = make(&req, ff.as_deref(), cloud);
                            let duration = if req.kind == Kind::Video && !cloud { crate::shell::media_duration(&req.key.path) } else { None };
                            (image, duration)
                        });
                        if tx.send(done).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                    }
                })
                .expect("spawn thumbnail worker");
        }
        Thumbs { queue, rx, textures: HashMap::new(), durations: HashMap::new(), pending: HashSet::new(), failed: HashMap::new(), order: VecDeque::new(), ffmpeg }
    }

    /// Whether thumbnails can be made for this kind of file at all (others
    /// just show their drawn icon).
    pub fn can_make(&self, kind: Kind, ext: &str) -> bool {
        if cfg!(windows) {
            return true;
        }
        match kind {
            Kind::Image => DECODABLE_IMAGE_EXT.contains(&ext),
            Kind::Video => self.ffmpeg.is_some(),
            _ => false,
        }
    }

    /// Take finished thumbnails and upload them. Call once per frame.
    pub fn poll(&mut self, ctx: &egui::Context) {
        for _ in 0..24 {
            let Ok(d) = self.rx.try_recv() else { break };
            self.pending.remove(&d.key);
            if let Some(s) = d.duration {
                self.durations.insert(d.key.path.clone(), s);
            }
            let Some(img) = d.image else {
                // Try again later, a few times (hunt A A10: icons differed run to run).
                let tries = self.failed.get(&d.key).map_or(0, |f| f.0) + 1;
                match retry_after(tries) {
                    Some(wait) => {
                        self.failed.insert(d.key, (tries, Instant::now() + wait));
                        ctx.request_repaint_after(wait);
                    }
                    None => {
                        self.failed.remove(&d.key);
                        self.order.push_back(d.key.clone());
                        self.textures.insert(d.key, None);
                    }
                }
                continue;
            };
            self.failed.remove(&d.key);
            let tex = ctx.load_texture(format!("thumb:{}", d.key.path.display()), img, TextureOptions::LINEAR);
            self.order.push_back(d.key.clone());
            self.textures.insert(d.key, Some(tex));
        }
        if self.failed.len() > 4 * MAX_TEXTURES {
            self.failed.clear();
        }
        while self.textures.len() > MAX_TEXTURES {
            let Some(k) = self.order.pop_front() else { break };
            self.textures.remove(&k);
        }
    }

    /// The thumbnail if ready; otherwise queue it (once) and return None.
    /// `cloud` is what the listing says (`Entry::cloud`); the worker checks for itself.
    pub fn get(&mut self, path: &Path, modified: Option<SystemTime>, kind: Kind, ext: &str, cloud: bool) -> Option<&TextureHandle> {
        let key = Key { path: path.to_path_buf(), modified, cloud };
        if self.textures.contains_key(&key) {
            return self.textures.get(&key).and_then(|t| t.as_ref());
        }
        if self.failed.get(&key).is_some_and(|f| Instant::now() < f.1) {
            return None;
        }
        if !self.pending.contains(&key) && self.can_make(kind, ext) {
            self.pending.insert(key.clone());
            let mut items = self.queue.items.lock().unwrap();
            items.push_back(Request { key, kind, ext: ext.to_string() });
            // Don't let a fast scroll pile up thousands of stale requests.
            while items.len() > 400 {
                if let Some(old) = items.pop_front() {
                    self.pending.remove(&old.key);
                }
            }
            self.queue.cv.notify_one();
        }
        None
    }

    pub fn duration(&self, path: &Path) -> Option<f64> {
        self.durations.get(path).copied()
    }

    pub fn set_duration(&mut self, path: &Path, secs: f64) {
        self.durations.insert(path.to_path_buf(), secs);
    }

    /// Forget a file's thumbnail (it changed or was renamed).
    pub fn forget(&mut self, path: &Path) {
        self.textures.retain(|k, _| k.path != path);
        self.failed.retain(|k, _| k.path != path);
        self.pending.retain(|k| k.path != path);
        self.order.retain(|k| k.path != path);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_picture_that_crashes_the_reader_is_one_that_cant_be_read() {
        assert!(super::decode_image(std::path::Path::new("crashes.png"), 100).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn online_only_pictures_are_not_opened() {
        use super::*;
        crate::shell::init_thread();
        let d = std::env::temp_dir().join(format!("trees-thumbcloud-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("pic.png");
        image::RgbaImage::from_pixel(40, 30, image::Rgba([200, 10, 10, 255])).save(&p).unwrap();
        crate::cloud::mark_for_test(&p, true);
        let req = Request { key: Key { path: p.clone(), modified: None, cloud: true }, kind: Kind::Image, ext: "png".into() };
        assert!(make(&req, None, crate::cloud::online_only(&p)).is_none());
        assert!(load_preview_image(&p, 100).is_none());
        crate::cloud::mark_for_test(&p, false);
        assert!(make(&req, None, crate::cloud::online_only(&p)).is_some());
        assert!(load_preview_image(&p, 100).is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_worker_that_crashes_still_answers() {
        let key = super::Key { path: "a.png".into(), modified: None, cloud: false };
        let done = super::answer(key.clone(), || panic!("for the test"));
        assert!(done.key == key && done.image.is_none() && done.duration.is_none());
        assert_eq!(super::answer(key, || (None, Some(3.0))).duration, Some(3.0));
    }

    /// The workers themselves: more crashes than there are of them, and then a
    /// picture.
    #[test]
    fn crashes_leave_all_workers_at_work() {
        use super::{egui, Kind, Thumbs, WORKERS};
        let d = std::env::temp_dir().join(format!("trees-thumbs-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let good = d.join("good.png");
        image::RgbaImage::from_pixel(40, 30, image::Rgba([200, 10, 10, 255])).save(&good).unwrap();
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |_| {});
        let mut t = Thumbs::new(&ctx);
        for i in 0..WORKERS + 2 {
            t.get(&d.join(i.to_string()).join("crashes its worker.png"), None, Kind::Image, "png", false);
        }
        let all = |t: &mut Thumbs| {
            let began = std::time::Instant::now();
            while !t.pending.is_empty() {
                assert!(began.elapsed() < std::time::Duration::from_secs(20), "{} never answered", t.pending.len());
                t.poll(&ctx);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        all(&mut t);
        assert_eq!(t.failed.len(), WORKERS + 2);
        t.get(&good, None, Kind::Image, "png", false);
        all(&mut t);
        assert!(t.get(&good, None, Kind::Image, "png", false).is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn failed_thumbnails_are_retried_then_given_up() {
        let waits: Vec<_> = (0..6).map(super::retry_after).collect();
        assert!(waits[1..4].iter().all(Option::is_some), "a few retries");
        assert!(waits[1] < waits[2] && waits[2] < waits[3], "backing off");
        assert!(waits[4].is_none() && waits[5].is_none(), "then the drawn icon stays");
    }

    #[test]
    fn ffmpeg_only_opens_the_local_file() {
        for (name, skip) in [("-y.mp4", true), ("http://x/a.mp4", false), ("concat:a|b.mp4", true)] {
            let a = super::frame_args(std::path::Path::new(name), skip);
            let at = |s: &str| a.iter().position(|x| x == s).unwrap();
            assert_eq!(a[at("-protocol_whitelist") + 1], "file");
            assert!(at("-protocol_whitelist") < at("-i"), "an input option");
            assert_eq!(a[at("-i") + 1], format!("file:{name}").as_str());
            assert!(!a.iter().any(|x| x == name));
            assert_eq!(a.iter().any(|x| x == "-ss"), skip);
        }
    }
}

/// `cloud`: only what Windows already has cached, the file itself stays closed.
fn make(req: &Request, ffmpeg: Option<&Path>, cloud: bool) -> Option<ColorImage> {
    let path = &req.key.path;
    #[cfg(test)]
    assert!(!path.ends_with("crashes its worker.png"), "a test's crash");
    if let Some((w, h, px, premul)) = crate::shell::thumbnail(path, THUMB_PX, cloud) {
        let size = [w as usize, h as usize];
        return Some(if premul { ColorImage::from_rgba_premultiplied(size, &px) } else { ColorImage::from_rgba_unmultiplied(size, &px) });
    }
    if cloud {
        return None;
    }
    match req.kind {
        Kind::Image if DECODABLE_IMAGE_EXT.contains(&req.ext.as_str()) => decode_image(path, THUMB_PX),
        Kind::Video => ffmpeg.and_then(|ff| video_frame(ff, path)),
        _ => None,
    }
}

/// None for a picture that can't be read, also when reading it crashes: the
/// thread that asked has more to do.
pub fn decode_image(path: &Path, px: u32) -> Option<ColorImage> {
    std::panic::catch_unwind(|| decode(path, px)).ok().flatten()
}

fn decode(path: &Path, px: u32) -> Option<ColorImage> {
    #[cfg(test)]
    assert!(!path.ends_with("crashes.png"), "a test's crash");
    let img = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.decode().ok()?;
    let img = if img.width() > px || img.height() > px { img.thumbnail(px, px) } else { img };
    let rgba = img.to_rgba8();
    Some(ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw()))
}

/// Full-size-ish image for the preview pane (long side up to `px`).
pub fn load_preview_image(path: &Path, px: u32) -> Option<ColorImage> {
    let cloud = crate::cloud::online_only(path);
    let decoded = if cloud { None } else { decode_image(path, px) };
    decoded.or_else(|| crate::shell::thumbnail(path, px, cloud).map(|(w, h, p, pm)| {
        if pm { ColorImage::from_rgba_premultiplied([w as usize, h as usize], &p) } else { ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &p) }
    }))
}

/// ffmpeg's arguments for one small PNG frame of `path` on stdout. Input
/// options go before `-i`: only local files may be opened (a playlist or
/// reference movie could name an address), and `file:` in front of the path
/// means it's never read as an option or another protocol.
fn frame_args(path: &Path, skip_in: bool) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = ["-v", "error", "-protocol_whitelist", "file"].map(Into::into).into();
    if skip_in {
        a.extend(["-ss", "8"].map(Into::into));
    }
    let mut input = std::ffi::OsString::from("file:");
    input.push(path);
    a.push("-i".into());
    a.push(input);
    a.extend(["-frames:v", "1", "-vf"].map(Into::into));
    a.push(format!("scale={THUMB_PX}:-2").into());
    a.extend(["-f", "image2pipe", "-vcodec", "png", "-"].map(Into::into));
    a
}

fn video_frame(ffmpeg: &Path, path: &Path) -> Option<ColorImage> {
    // A frame a little way in (the first is often black), scaled down.
    let out = std::process::Command::new(ffmpeg)
        .args(frame_args(path, true))
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let bytes = if out.stdout.is_empty() {
        // Shorter than 8 s: take the first frame.
        std::process::Command::new(ffmpeg)
            .args(frame_args(path, false))
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?
            .stdout
    } else {
        out.stdout
    };
    let img = image::load_from_memory(&bytes).ok()?.to_rgba8();
    Some(ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw()))
}

fn find_ffmpeg() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Ok(me) = std::env::current_exe() {
        if let Some(d) = me.parent() {
            dirs.insert(0, d.to_path_buf());
        }
    }
    dirs.into_iter().map(|d| d.join(exe)).find(|p| p.is_file())
}
