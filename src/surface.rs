//! A GL texture that an mpv render context draws into, shown by egui as an
//! image. The hover preview and the preview pane each own one.
//! (Trimmed from scrub's `surface.rs`: no color sampling.)

use eframe::egui::TextureId;
use eframe::glow::{self, HasContext};

use crate::mpv::RenderContext;

pub struct Surface {
    pub render: Option<RenderContext>,
    tex: Option<glow::Texture>,
    fbo: Option<glow::Framebuffer>,
    w: i32,
    h: i32,
    tex_id: Option<TextureId>,
}

impl Surface {
    pub fn new(render: Option<RenderContext>) -> Self {
        Self { render, tex: None, fbo: None, w: 0, h: 0, tex_id: None }
    }

    /// Make sure the texture is `w`x`h`, then draw mpv's newest frame into it
    /// if there is one. Returns the texture and whether a new frame was drawn.
    /// Must run on the GL thread (inside eframe's update).
    pub fn update(&mut self, gl: &glow::Context, frame: &mut eframe::Frame, w: i32, h: i32) -> (Option<TextureId>, bool) {
        if w <= 0 || h <= 0 {
            return (self.tex_id, false);
        }
        let resized = unsafe { self.ensure(gl, frame, w, h) };
        let mut drew = false;
        if let (Some(r), Some(fbo)) = (&self.render, self.fbo) {
            if r.needs_frame() || resized {
                unsafe {
                    gl.disable(glow::FRAMEBUFFER_SRGB);
                    // egui leaves its last clip rect as the scissor; it would crop mpv's frame.
                    gl.disable(glow::SCISSOR_TEST);
                    gl.disable(glow::BLEND);
                    r.render(fbo.0.get() as i32, w, h);
                    reset_gl(gl);
                }
                drew = true;
            }
        }
        (self.tex_id, drew)
    }

    unsafe fn ensure(&mut self, gl: &glow::Context, frame: &mut eframe::Frame, w: i32, h: i32) -> bool {
        if self.tex.is_none() {
            let tex = gl.create_texture().expect("create texture");
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            gl.bind_texture(glow::TEXTURE_2D, None);
            self.fbo = Some(gl.create_framebuffer().expect("create framebuffer"));
            self.tex_id = Some(frame.register_native_glow_texture(tex));
            self.tex = Some(tex);
        }
        if self.w == w && self.h == h {
            return false;
        }
        let (tex, fbo) = (self.tex.unwrap(), self.fbo.unwrap());
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        // SRGB8_ALPHA8: egui decodes sampled textures from sRGB, and mpv's
        // pixels are already sRGB (plain RGBA8 washes the picture out).
        gl.tex_image_2d(
            glow::TEXTURE_2D, 0, glow::SRGB8_ALPHA8 as i32, w, h, 0,
            glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(None),
        );
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(tex), 0);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        self.w = w;
        self.h = h;
        true
    }
}

/// mpv leaves its own GL state behind; put back what egui's painter expects
/// (the same list scrub resets after every mpv render).
unsafe fn reset_gl(gl: &glow::Context) {
    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
    for unit in 0..8 {
        gl.bind_sampler(unit, None);
    }
    gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
    gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
    gl.bind_buffer(glow::ARRAY_BUFFER, None);
    gl.bind_vertex_array(None);
    gl.use_program(None);
    gl.active_texture(glow::TEXTURE0);
    gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
    gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, 0);
    gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, 0);
    gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
    gl.pixel_store_i32(glow::PACK_ROW_LENGTH, 0);
    gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
    gl.disable(glow::STENCIL_TEST);
    gl.disable(glow::RASTERIZER_DISCARD);
    gl.color_mask(true, true, true, true);
}

/// End of a frame: put GL back the way egui's painter wants it (in case a
/// player left something bound), then wait for the display's next refresh.
/// Call last in `update`, on the GL thread. `video`: a preview is playing or about to.
pub fn end_frame(gl: Option<&glow::Context>, video: bool) {
    if let Some(gl) = gl {
        unsafe {
            if gl.get_parameter_i32(glow::FRAMEBUFFER_BINDING) != 0 {
                reset_gl(gl);
            }
        }
    }
    pace(video);
}

/// How many screen refreshes one frame lasts. A hover preview redraws the
/// window all the time. On a 240 Hz screen that's a frame every 4 ms, which
/// the window can't always keep, so the gaps come out uneven; a screen with
/// variable refresh (G-Sync, FreeSync) may follow them and flicker. There,
/// draw every second (360 Hz: third) refresh, evenly, while a video plays.
/// Slower screens keep every refresh. The steps are at 236, 354... Hz, away
/// from real refresh rates: the measured one wobbles a little.
fn refreshes_per_frame(hz: f64, video: bool) -> i64 {
    if video { ((hz / 118.0) as i64).max(1) } else { 1 }
}

/// Frame pacing without GL vsync (see main.rs), ported from scrub: let each
/// frame go just after a vblank, one per refresh, using the compositor's
/// timing and a high-resolution waitable timer. A free-running timer at
/// "about" the refresh rate drifts against the display: every so often two
/// frames land in one refresh and none in the next, which shows as a stutter.
/// (DwmFlush waits two refreshes too often.) TREES_NO_PACE=1: uncapped.
pub fn pace(video: bool) {
    #[cfg(not(windows))]
    let _ = video;
    #[cfg(windows)]
    {
        use std::time::Duration;
        use windows::Win32::Graphics::Dwm::{DwmGetCompositionTimingInfo, DWM_TIMING_INFO};
        use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("TREES_VSYNC").is_none() && std::env::var_os("TREES_NO_PACE").is_none()) {
            return;
        }
        thread_local! {
            // (when the last frame was let go, QPC ticks; ticks per second; timer handle)
            static ST: std::cell::Cell<(i64, i64, isize)> = const { std::cell::Cell::new((0, 0, 0)) };
            // (read at, vblank, period): the compositor's timing, read about once a second.
            static DWM: std::cell::Cell<(i64, i64, i64)> = const { std::cell::Cell::new((0, 0, 0)) };
        }
        let qpc = || {
            let mut q = 0i64;
            unsafe {
                let _ = QueryPerformanceCounter(&mut q);
            }
            q
        };
        ST.with(|st| {
            let (last, mut freq, mut timer) = st.get();
            if freq == 0 {
                unsafe {
                    let _ = QueryPerformanceFrequency(&mut freq);
                }
                freq = freq.max(1);
            }
            let now = qpc();
            let (read_at, vb, per) = DWM.with(|d| d.get());
            let (ok, vblank, period) = if read_at > 0 && now - read_at < freq && per > 0 {
                (true, vb, per)
            } else {
                let mut ti = DWM_TIMING_INFO { cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32, ..Default::default() };
                let ok = unsafe { DwmGetCompositionTimingInfo(windows::Win32::Foundation::HWND::default(), &mut ti) }.is_ok();
                let r = (ok, ti.qpcVBlank as i64, ti.qpcRefreshPeriod as i64);
                DWM.with(|d| d.set((now, r.1, r.2)));
                r
            };
            let every = if ok && period > 0 { refreshes_per_frame(freq as f64 / period as f64, video) } else { 1 };
            // A frame that already took its whole turn goes out at once.
            let late = ok && last > 0 && period > 0 && now - last >= every * period;
            let target = if late {
                now
            } else if ok && period > freq / 500 && period < freq / 20 && vblank > 0 {
                let base = vblank + freq / 1000; // 1 ms after the vblank
                let k = if now >= base { (now - base) / period + 1 } else { 0 };
                let mut t = base + k * period;
                while last > 0 && t - last < every * period - period / 2 {
                    t += period; // never two frames in one turn
                }
                t
            } else {
                (last + freq / 60).max(now) // no timing info: plain 60 Hz cap
            };
            if target > now {
                let wait = Duration::from_nanos(((target - now) as i128 * 1_000_000_000 / freq as i128) as u64);
                if timer == 0 {
                    timer = unsafe {
                        windows::Win32::System::Threading::CreateWaitableTimerExW(
                            None,
                            windows::core::PCWSTR::null(),
                            windows::Win32::System::Threading::CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                            0x1F0003, // TIMER_ALL_ACCESS
                        )
                    }
                    .map(|h| h.0 as isize)
                    .unwrap_or(-1);
                }
                let due = -((wait.as_nanos() / 100) as i64); // relative, 100 ns units
                let waited = timer > 0
                    && unsafe {
                        let h = windows::Win32::Foundation::HANDLE(timer as *mut core::ffi::c_void);
                        windows::Win32::System::Threading::SetWaitableTimer(h, &due, 0, None, None, false).is_ok()
                            && windows::Win32::System::Threading::WaitForSingleObject(h, 100).0 == 0
                    };
                if !waited {
                    std::thread::sleep(wait);
                }
            }
            st.set((qpc(), freq, timer));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::refreshes_per_frame;

    #[test]
    fn a_playing_preview_draws_at_an_even_rate_the_window_can_keep() {
        for (hz, want) in [(59.94, 1), (75.0, 1), (120.0, 1), (143.9, 1), (165.0, 1), (179.998, 1), (180.002, 1), (239.76, 2), (240.01, 2), (299.99, 2), (300.01, 2), (359.9, 3), (360.1, 3), (480.0, 4)] {
            assert_eq!(refreshes_per_frame(hz, true), want, "{hz} Hz");
        }
        // Nothing playing: every refresh, so scrolling stays as smooth as the screen.
        assert_eq!(refreshes_per_frame(239.76, false), 1);
    }
}
