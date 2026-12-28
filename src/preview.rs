//! Live video in the browser, scrub-style:
//! - `Player` plays a video into a GL texture: the hover preview on a tile
//!   (muted, hopping through the video, Shift+wheel skims) and the preview
//!   pane's player (with controls).
//! - `probe` reads a video's details (codec, size, tracks...) with a headless
//!   mpv, for the info card.
//!
//! The hover logic follows scrub's library view (same author).

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui::{self, TextureId};

use crate::mpv::{self, Event, GetProcFn, Mpv, PropValue, RenderContext};
use crate::surface::Surface;

/// Rest the mouse this long on a tile before its preview starts.
pub const HOVER_DELAY: f64 = 0.35;
/// The hover preview hops to a new part of the video this often.
const JUMP_EVERY: f64 = 4.0;
const JUMPS: [f64; 5] = [25.0, 42.0, 58.0, 74.0, 88.0];

pub unsafe extern "C" fn repaint_cb(ctx: *mut c_void) {
    (*(ctx as *const egui::Context)).request_repaint();
}

pub struct Player {
    // Field order matters: the surface's renderer must drop before its mpv.
    pub surface: Surface,
    pub mpv: Mpv,
    pub path: Option<PathBuf>,
    pub muted: bool,
    pub paused: bool,
    pub ready: bool,
    /// Hover previews hop through the video on their own.
    pub auto_jump: bool,
    started: f64,
    jumps: u32,
    pub position: f64,
    pub duration: f64,
    pub volume: f64,
    /// The tile's track bar shows until then (after Shift+wheel).
    pub bar_until: f64,
    pub failed: bool,
}

impl Player {
    /// # Safety
    /// GL context current; `proc_ctx` valid for this call; `repaint` valid
    /// for the app's lifetime.
    pub unsafe fn new(get_proc: GetProcFn, proc_ctx: *mut c_void, repaint: *mut c_void, hover: bool) -> Result<Self> {
        let mpv = Mpv::new()?;
        for (k, v) in [
            ("vo", "libmpv"),
            ("hwdec", "auto-safe"),
            ("keep-open", "yes"),
            ("idle", "yes"),
            ("config", "no"),
            ("terminal", "no"),
            ("input-default-bindings", "no"),
            ("osd-level", "0"),
            ("resume-playback", "no"),
            ("audio-display", "no"),
            ("sid", if hover { "no" } else { "auto" }),
            ("mute", if hover { "yes" } else { "no" }),
            ("pause", if hover { "no" } else { "yes" }),
            // Don't rewrite the files' "last played" anywhere, and cache little.
            ("cache", "no"),
        ] {
            mpv.set_option(k, v)?;
        }
        mpv.initialize()?;
        mpv.observe("time-pos", mpv::FORMAT_DOUBLE)?;
        mpv.observe("duration", mpv::FORMAT_DOUBLE)?;
        mpv.observe("pause", mpv::FORMAT_FLAG)?;
        mpv.set_wakeup_callback(Some(repaint_cb), repaint);
        let render = RenderContext::new(&mpv, get_proc, proc_ctx)?;
        render.set_update_callback(Some(repaint_cb), repaint);
        Ok(Self {
            surface: Surface::new(Some(render)),
            mpv,
            path: None,
            muted: hover,
            paused: !hover,
            ready: false,
            auto_jump: hover,
            started: 0.0,
            jumps: 0,
            position: 0.0,
            duration: 0.0,
            volume: 100.0,
            bar_until: 0.0,
            failed: false,
        })
    }

    /// Start `path`. Hover previews start 10% in, muted unless `sound`.
    pub fn load(&mut self, path: &Path, now: f64, sound: bool, start_pct: f64, paused: bool) {
        let _ = self.mpv.set_property("mute", if sound { "no" } else { "yes" });
        let _ = self.mpv.set_property("start", &format!("{start_pct}%"));
        let _ = self.mpv.set_property("pause", if paused { "yes" } else { "no" });
        if self.mpv.command_async(&["loadfile", &path.to_string_lossy()]).is_ok() {
            self.path = Some(path.to_path_buf());
            self.muted = !sound;
            self.paused = paused;
            self.ready = false;
            self.failed = false;
            self.started = now;
            self.jumps = 0;
            self.position = 0.0;
            self.duration = 0.0;
            self.bar_until = 0.0;
        }
    }

    pub fn stop(&mut self) {
        if self.path.take().is_some() {
            let _ = self.mpv.command_async(&["stop"]);
        }
        self.ready = false;
    }

    pub fn toggle_sound(&mut self) {
        self.muted = !self.muted;
        let _ = self.mpv.set_property("mute", if self.muted { "yes" } else { "no" });
    }

    pub fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        let _ = self.mpv.set_property("pause", if self.paused { "yes" } else { "no" });
    }

    pub fn set_volume(&mut self, v: f64) {
        self.volume = v.clamp(0.0, 130.0);
        let _ = self.mpv.set_property_async("volume", &format!("{:.0}", self.volume));
    }

    /// Shift + wheel: skim, 3% of the video per notch (down = later).
    /// Pushes back the automatic jumps so they don't undo the skim.
    pub fn skim(&mut self, notches: f64, now: f64) {
        let _ = self.mpv.command_async(&["seek", &format!("{}", notches * 3.0), "relative-percent+keyframes"]);
        self.started = now - JUMP_EVERY * self.jumps as f64;
        self.bar_until = now + 1.6;
    }

    /// Jump to a fraction of the video (dragging a track bar).
    pub fn seek_to(&mut self, frac: f64, now: f64, exact: bool) {
        let mode = if exact { "absolute-percent+exact" } else { "absolute-percent+keyframes" };
        let _ = self.mpv.command_async(&["seek", &format!("{:.3}", frac.clamp(0.0, 1.0) * 100.0), mode]);
        if self.duration > 0.0 {
            self.position = frac.clamp(0.0, 1.0) * self.duration;
        }
        self.started = now - JUMP_EVERY * self.jumps as f64;
        self.bar_until = now + 1.6;
    }

    pub fn seek_by(&mut self, secs: f64) {
        let _ = self.mpv.command_async(&["seek", &format!("{secs}"), "relative"]);
    }

    pub fn fraction(&self) -> Option<f64> {
        (self.duration > 0.0).then(|| (self.position / self.duration).clamp(0.0, 1.0))
    }

    pub fn tick(&mut self, now: f64) {
        while let Some(ev) = self.mpv.poll_event() {
            match ev {
                Event::Property { name, value: PropValue::Double(v) } => {
                    if name == "time-pos" {
                        self.position = v;
                    } else if name == "duration" {
                        self.duration = v;
                    }
                }
                Event::Property { name, value: PropValue::Flag(f) } if name == "pause" => self.paused = f,
                Event::EndFile { reason, .. } if reason == mpv::END_FILE_ERROR => self.failed = true,
                _ => {}
            }
        }
        if self.auto_jump && self.path.is_some() && now - self.started >= JUMP_EVERY * (self.jumps + 1) as f64 {
            let pct = JUMPS[self.jumps as usize % JUMPS.len()];
            self.jumps += 1;
            let _ = self.mpv.command_async(&["seek", &pct.to_string(), "absolute-percent+keyframes"]);
        }
    }

    /// Draw the newest frame into the texture; returns it once a real frame
    /// is there (the first frames after a load are often black).
    pub fn frame(&mut self, gl: &eframe::glow::Context, frame: &mut eframe::Frame, w: i32, h: i32, now: f64) -> Option<TextureId> {
        self.path.as_ref()?;
        let (tex, drew) = self.surface.update(gl, frame, w, h);
        if drew && now - self.started > 0.25 {
            self.ready = true;
        }
        if self.ready { tex } else { None }
    }
}

/// Shift + mouse wheel this frame, as notches (positive = wheel down =
/// later in the video). egui may turn Shift+wheel into horizontal scrolling,
/// so both axes count. (From scrub.)
pub fn shift_wheel_notches(ctx: &egui::Context) -> Option<f64> {
    let (shift, d) = ctx.input(|i| (i.modifiers.shift, i.raw_scroll_delta.y + i.raw_scroll_delta.x));
    if !shift || d == 0.0 {
        return None;
    }
    let n = (d.abs() / 50.0).round().max(1.0) as f64;
    Some(-n * d.signum() as f64)
}

pub fn clock(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "--:--".into();
    }
    let s = secs as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// What the info card shows about a video or audio file.
#[derive(Clone, Debug, Default)]
pub struct MediaInfo {
    pub duration: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub channels: Option<String>,
    pub sample_rate: Option<u32>,
    pub container: Option<String>,
    pub hdr: Option<String>,
    pub title: Option<String>,
    pub audio_tracks: Vec<String>,
    pub sub_tracks: Vec<String>,
    pub bitrate: Option<f64>,
}

/// Read a media file's details with a headless mpv (no window, no sound).
/// Takes up to a few seconds; run it off the UI thread.
pub fn probe(path: &Path) -> Option<MediaInfo> {
    let m = Mpv::new().ok()?;
    for (k, v) in [("vo", "null"), ("ao", "null"), ("pause", "yes"), ("idle", "yes"), ("config", "no"), ("terminal", "no"), ("sid", "no"), ("osd-level", "0")] {
        m.set_option(k, v).ok()?;
    }
    m.initialize().ok()?;
    m.command(&["loadfile", &path.to_string_lossy()]).ok()?;
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut loaded = false;
    while Instant::now() < deadline {
        match m.poll_event() {
            Some(Event::FileLoaded) => {
                loaded = true;
            }
            Some(Event::PlaybackRestart) if loaded => break,
            Some(Event::EndFile { reason, .. }) if reason == mpv::END_FILE_ERROR => return None,
            Some(_) => {}
            None => std::thread::sleep(Duration::from_millis(15)),
        }
    }
    if !loaded {
        return None;
    }
    let get = |p: &str| m.get_property(p).filter(|s| !s.is_empty());
    let num = |p: &str| get(p).and_then(|s| s.parse::<f64>().ok());
    let mut info = MediaInfo {
        duration: num("duration"),
        width: num("video-params/w").or_else(|| num("width")).map(|v| v as u32),
        height: num("video-params/h").or_else(|| num("height")).map(|v| v as u32),
        fps: num("container-fps").or_else(|| num("estimated-vf-fps")),
        video_codec: get("video-format").or_else(|| get("video-codec")),
        audio_codec: get("audio-codec-name"),
        channels: get("audio-params/hr-channels").or_else(|| get("audio-params/channel-count")),
        sample_rate: num("audio-params/samplerate").map(|v| v as u32),
        container: get("file-format"),
        hdr: get("video-params/gamma").filter(|g| matches!(g.as_str(), "pq" | "hlg")).map(|g| if g == "pq" { "HDR10 / PQ".into() } else { "HLG".into() }),
        title: get("metadata/by-key/title"),
        ..Default::default()
    };
    let n = num("track-list/count").unwrap_or(0.0) as usize;
    for i in 0..n {
        let ty = get(&format!("track-list/{i}/type")).unwrap_or_default();
        let lang = get(&format!("track-list/{i}/lang"));
        let title = get(&format!("track-list/{i}/title"));
        let codec = get(&format!("track-list/{i}/codec"));
        let label = [lang, title, codec].into_iter().flatten().collect::<Vec<_>>().join(" · ");
        let label = if label.is_empty() { format!("Track {}", i + 1) } else { label };
        match ty.as_str() {
            "audio" => info.audio_tracks.push(label),
            "sub" => info.sub_tracks.push(label),
            _ => {}
        }
    }
    if let (Some(d), Ok(md)) = (info.duration, std::fs::metadata(path)) {
        if d > 0.0 {
            info.bitrate = Some(md.len() as f64 * 8.0 / d);
        }
    }
    Some(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_formats() {
        assert_eq!(clock(5.0), "0:05");
        assert_eq!(clock(65.4), "1:05");
        assert_eq!(clock(3725.0), "1:02:05");
        assert_eq!(clock(f64::NAN), "--:--");
    }

    /// Needs libmpv and ffmpeg; makes a 3-second clip and reads it back.
    #[test]
    #[ignore]
    fn probe_reads_a_clip() {
        let dir = std::env::temp_dir().join(format!("trees-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=duration=3:size=320x240:rate=25", "-f", "lavfi", "-i", "sine=duration=3", "-shortest"])
            .arg(&clip)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "ffmpeg needed");
        let info = probe(&clip).expect("probe");
        assert_eq!((info.width, info.height), (Some(320), Some(240)));
        assert!((info.duration.unwrap() - 3.0).abs() < 0.2);
        assert_eq!(info.audio_tracks.len(), 1);
        // A playlist posing as a video isn't followed, not even to a local file.
        let list = dir.join("list.mp4");
        std::fs::write(&list, format!("#EXTM3U\n#EXTINF:3,\n{}\n", clip.display())).unwrap();
        assert!(probe(&list).is_none_or(|i| i.width.is_none()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
