//! Minimal libmpv bindings, loaded at runtime.
//!
//! Why load the DLL at runtime (libloading) instead of linking it:
//! the usual Windows libmpv builds ship a MinGW import library (`libmpv.dll.a`),
//! not an MSVC `.lib`, so linking needs an extra conversion step. Loading at
//! startup skips that, and if the DLL is missing we can show a readable error
//! instead of Windows' "DLL not found" crash dialog.
//!
//! Adapted from scrub's `mpv.rs` (same author). trees only needs libmpv for
//! hover previews and the preview pane, so a missing DLL just turns those off.
//! If scrub is installed, trees borrows its libmpv-2.dll.
//!
//! Only the ~15 functions trees needs are bound. Struct layouts and constants
//! mirror `vendor/mpv/include/mpv/{client,render,render_gl}.h` (client API 2.x).

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::OnceLock;

use anyhow::{anyhow, bail, Context, Result};
use libloading::Library;

pub const FORMAT_STRING: c_int = 1;
pub const FORMAT_FLAG: c_int = 3;
pub const FORMAT_DOUBLE: c_int = 5;

const EVENT_NONE: c_int = 0;
const EVENT_SHUTDOWN: c_int = 1;
const EVENT_END_FILE: c_int = 7;
const EVENT_FILE_LOADED: c_int = 8;
const EVENT_PLAYBACK_RESTART: c_int = 21;
/// mpv_end_file_reason: the file couldn't be played.
pub const END_FILE_EOF: c_int = 0;
pub const END_FILE_ERROR: c_int = 4;
const EVENT_PROPERTY_CHANGE: c_int = 22;

const RENDER_PARAM_INVALID: c_int = 0;
const RENDER_PARAM_API_TYPE: c_int = 1;
const RENDER_PARAM_OPENGL_INIT_PARAMS: c_int = 2;
const RENDER_PARAM_OPENGL_FBO: c_int = 3;
const RENDER_PARAM_FLIP_Y: c_int = 4;
const RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;
const RENDER_UPDATE_FRAME: u64 = 1;

#[repr(C)]
struct RawEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

/// mpv_event_end_file (leading fields only; we only read these).
#[repr(C)]
struct RawEventEndFile {
    reason: c_int,
    error: c_int,
}

#[repr(C)]
struct RawEventProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct RenderParam {
    kind: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct OpenGlInitParams {
    get_proc_address: GetProcFn,
    get_proc_address_ctx: *mut c_void,
}

#[repr(C)]
struct OpenGlFbo {
    fbo: c_int,
    w: c_int,
    h: c_int,
    internal_format: c_int,
}

pub type Callback = unsafe extern "C" fn(*mut c_void);
pub type GetProcFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;

struct Api {
    create: unsafe extern "C" fn() -> *mut c_void,
    initialize: unsafe extern "C" fn(*mut c_void) -> c_int,
    terminate_destroy: unsafe extern "C" fn(*mut c_void),
    set_option_string: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
    set_property_string: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
    command: unsafe extern "C" fn(*mut c_void, *mut *const c_char) -> c_int,
    command_async: unsafe extern "C" fn(*mut c_void, u64, *mut *const c_char) -> c_int,
    set_property_async: unsafe extern "C" fn(*mut c_void, u64, *const c_char, c_int, *mut c_void) -> c_int,
    get_property_string: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char,
    free: unsafe extern "C" fn(*mut c_void),
    observe_property: unsafe extern "C" fn(*mut c_void, u64, *const c_char, c_int) -> c_int,
    wait_event: unsafe extern "C" fn(*mut c_void, f64) -> *mut RawEvent,
    set_wakeup_callback: unsafe extern "C" fn(*mut c_void, Option<Callback>, *mut c_void),
    error_string: unsafe extern "C" fn(c_int) -> *const c_char,
    render_create: unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *mut RenderParam) -> c_int,
    render_render: unsafe extern "C" fn(*mut c_void, *mut RenderParam) -> c_int,
    render_set_update_callback: unsafe extern "C" fn(*mut c_void, Option<Callback>, *mut c_void),
    render_update: unsafe extern "C" fn(*mut c_void) -> u64,
    render_free: unsafe extern "C" fn(*mut c_void),
    // Keeps the DLL mapped for as long as the function pointers above live.
    _lib: Library,
}

/// Set on every player before it starts. trees plays files just because the
/// mouse is over them, so a file must not be able to run a script, start a
/// downloader, or make mpv open anything else (other files, the network).
const LOCKDOWN: &[(&str, &str)] = &[
    ("config", "no"),
    ("load-scripts", "no"),
    ("ytdl", "no"),
    // Playlists, reference movies, linked chapters: don't follow them.
    ("access-references", "no"),
    ("load-unsafe-playlists", "no"),
    // And if a demuxer opens something by itself, only local files.
    ("demuxer-lavf-o", "protocol_whitelist=file"),
];
/// Options of features a libmpv can be built without (scripting): when it
/// doesn't know them there is nothing to turn off.
const LOCKDOWN_OPTIONAL: &[&str] = &["load-scripts", "ytdl"];
const ERROR_OPTION_NOT_FOUND: c_int = -5;

static API: OnceLock<Api> = OnceLock::new();

fn candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(p) = std::env::var_os("TREES_LIBMPV") {
        v.push(PathBuf::from(p));
    }
    let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf));
    if cfg!(windows) {
        if let Some(dir) = exe_dir {
            v.push(dir.join("libmpv-2.dll"));
        }
        // The checkout's copy, for development only: a released trees must
        // not load a DLL from the path it happened to be built in.
        #[cfg(any(debug_assertions, test))]
        v.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vendor/mpv/libmpv-2.dll"));
        // scrub's installer puts libmpv next to scrub.exe (per-user or per-machine).
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            v.push(PathBuf::from(local).join("Programs").join("scrub").join("libmpv-2.dll"));
        }
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            v.push(PathBuf::from(pf).join("scrub").join("libmpv-2.dll"));
        }
    } else if cfg!(target_os = "macos") {
        if let Some(dir) = exe_dir {
            v.push(dir.join("../Frameworks/libmpv.2.dylib"));
            v.push(dir.join("libmpv.2.dylib"));
        }
        v.push(PathBuf::from("/opt/homebrew/lib/libmpv.2.dylib"));
        v.push(PathBuf::from("/usr/local/lib/libmpv.2.dylib"));
    } else {
        if let Some(dir) = exe_dir {
            v.push(dir.join("libmpv.so.2"));
        }
        v.push(PathBuf::from("libmpv.so.2"));
    }
    v
}

fn api() -> Result<&'static Api> {
    if let Some(a) = API.get() {
        return Ok(a);
    }
    let mut tried = Vec::new();
    for path in candidates() {
        match unsafe { load(&path) } {
            Ok(a) => return Ok(API.get_or_init(|| a)),
            Err(e) => tried.push(format!("{}: {e:#}", path.display())),
        }
    }
    bail!(
        "couldn't load libmpv.\nTried:\n  {}\n\n{}",
        tried.join("\n  "),
        if cfg!(windows) {
            "Put libmpv-2.dll next to trees.exe (scripts/fetch-libmpv.ps1), install scrub, or set TREES_LIBMPV."
        } else if cfg!(target_os = "macos") {
            "Install mpv (brew install mpv) or set TREES_LIBMPV."
        } else {
            "Install libmpv (libmpv2 / mpv-libs) or set TREES_LIBMPV."
        }
    )
}

unsafe fn load(path: &Path) -> Result<Api> {
    let lib = Library::new(path)?;
    // Each symbol is copied out as a plain fn pointer, so the borrow of `lib`
    // ends here and `lib` can then be moved into the struct.
    macro_rules! sym {
        ($name:literal) => {
            *lib.get(concat!($name, "\0").as_bytes()).context($name)?
        };
    }
    let create = sym!("mpv_create");
    let initialize = sym!("mpv_initialize");
    let terminate_destroy = sym!("mpv_terminate_destroy");
    let set_option_string = sym!("mpv_set_option_string");
    let set_property_string = sym!("mpv_set_property_string");
    let command = sym!("mpv_command");
    let command_async = sym!("mpv_command_async");
    let set_property_async = sym!("mpv_set_property_async");
    let get_property_string = sym!("mpv_get_property_string");
    let free = sym!("mpv_free");
    let observe_property = sym!("mpv_observe_property");
    let wait_event = sym!("mpv_wait_event");
    let set_wakeup_callback = sym!("mpv_set_wakeup_callback");
    let error_string = sym!("mpv_error_string");
    let render_create = sym!("mpv_render_context_create");
    let render_render = sym!("mpv_render_context_render");
    let render_set_update_callback = sym!("mpv_render_context_set_update_callback");
    let render_update = sym!("mpv_render_context_update");
    let render_free = sym!("mpv_render_context_free");
    Ok(Api {
        create,
        initialize,
        terminate_destroy,
        set_option_string,
        set_property_string,
        command,
        command_async,
        set_property_async,
        get_property_string,
        free,
        observe_property,
        wait_event,
        set_wakeup_callback,
        error_string,
        render_create,
        render_render,
        render_set_update_callback,
        render_update,
        render_free,
        _lib: lib,
    })
}

fn cstr(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_| anyhow!("string contains a NUL byte: {s:?}"))
}

#[derive(Debug)]
pub enum PropValue {
    None,
    Double(f64),
    Flag(bool),
    Str(String),
}

#[derive(Debug)]
pub enum Event {
    Shutdown,
    FileLoaded,
    /// A seek finished (or playback started): the next frame is the new spot.
    PlaybackRestart,
    /// A file stopped: `reason` is mpv_end_file_reason (END_FILE_ERROR =
    /// couldn't play it), `error` an mpv error code when it failed.
    EndFile { reason: c_int, error: c_int },
    Property { name: String, value: PropValue },
    Other,
}

/// An mpv player instance. libmpv's client API is documented as thread-safe
/// ("Thread safety" in client.h), so this can be shared across threads; the
/// one exception is `poll_event`, which only the UI thread calls.
pub struct Mpv {
    api: &'static Api,
    handle: *mut c_void,
}

unsafe impl Send for Mpv {}
unsafe impl Sync for Mpv {}

impl Mpv {
    pub fn new() -> Result<Self> {
        let api = api()?;
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            bail!("mpv_create failed (out of memory?)");
        }
        let m = Self { api, handle };
        m.lock_down()?;
        // Diagnostics only: TREES_MUTE=1, test runs make no sound.
        if std::env::var_os("TREES_MUTE").is_some() {
            let _ = m.set_option("ao", "null");
        }
        // Diagnostics only: TREES_MPV_LOG=<file> keeps mpv's own log.
        if let Some(f) = std::env::var_os("TREES_MPV_LOG") {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _ = m.set_option("log-file", &format!("{}.{n}", f.to_string_lossy()));
        }
        Ok(m)
    }

    fn check(&self, rc: c_int, what: &str) -> Result<()> {
        if rc >= 0 {
            return Ok(());
        }
        let msg = unsafe { CStr::from_ptr((self.api.error_string)(rc)) };
        Err(anyhow!("{what}: {}", msg.to_string_lossy()))
    }

    fn lock_down(&self) -> Result<()> {
        for (name, value) in LOCKDOWN {
            let (n, v) = (cstr(name)?, cstr(value)?);
            let rc = unsafe { (self.api.set_option_string)(self.handle, n.as_ptr(), v.as_ptr()) };
            if rc == ERROR_OPTION_NOT_FOUND && LOCKDOWN_OPTIONAL.contains(name) {
                continue;
            }
            self.check(rc, &format!("option {name}={value}"))?;
        }
        Ok(())
    }

    pub fn set_option(&self, name: &str, value: &str) -> Result<()> {
        let (n, v) = (cstr(name)?, cstr(value)?);
        let rc = unsafe { (self.api.set_option_string)(self.handle, n.as_ptr(), v.as_ptr()) };
        self.check(rc, &format!("option {name}={value}"))
    }

    pub fn initialize(&self) -> Result<()> {
        let rc = unsafe { (self.api.initialize)(self.handle) };
        self.check(rc, "mpv_initialize")
    }

    pub fn set_property(&self, name: &str, value: &str) -> Result<()> {
        let (n, v) = (cstr(name)?, cstr(value)?);
        let rc = unsafe { (self.api.set_property_string)(self.handle, n.as_ptr(), v.as_ptr()) };
        self.check(rc, &format!("set {name}={value}"))
    }

    /// Run an mpv input command, e.g. `["seek", "10", "relative"]`.
    pub fn command(&self, args: &[&str]) -> Result<()> {
        let owned = args.iter().map(|a| cstr(a)).collect::<Result<Vec<_>>>()?;
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(ptr::null());
        let rc = unsafe { (self.api.command)(self.handle, ptrs.as_mut_ptr()) };
        self.check(rc, &format!("command {args:?}"))
    }

    /// `command`, without waiting for mpv to carry it out. The synchronous
    /// calls wait for the player's own thread, which can be busy for a
    /// couple of hundred ms (closing one file and opening the next): on the
    /// UI thread that's a visible hitch. Errors show up later as events.
    pub fn command_async(&self, args: &[&str]) -> Result<()> {
        let owned = args.iter().map(|a| cstr(a)).collect::<Result<Vec<_>>>()?;
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(ptr::null());
        // mpv copies the arguments before returning.
        let rc = unsafe { (self.api.command_async)(self.handle, 0, ptrs.as_mut_ptr()) };
        self.check(rc, &format!("command {args:?}"))
    }

    /// `set_property`, without waiting (see `command_async`).
    pub fn set_property_async(&self, name: &str, value: &str) -> Result<()> {
        let (n, v) = (cstr(name)?, cstr(value)?);
        let mut vp: *const c_char = v.as_ptr();
        // mpv copies the value before returning.
        let rc = unsafe { (self.api.set_property_async)(self.handle, 0, n.as_ptr(), FORMAT_STRING, &mut vp as *mut _ as *mut c_void) };
        self.check(rc, &format!("set {name}={value}"))
    }

    /// Read a property as text (None if it doesn't exist right now).
    pub fn get_property(&self, name: &str) -> Option<String> {
        let n = cstr(name).ok()?;
        unsafe {
            let p = (self.api.get_property_string)(self.handle, n.as_ptr());
            if p.is_null() {
                return None;
            }
            let s = CStr::from_ptr(p).to_string_lossy().into_owned();
            (self.api.free)(p as *mut c_void);
            Some(s)
        }
    }

    pub fn observe(&self, name: &str, format: c_int) -> Result<()> {
        let n = cstr(name)?;
        let rc = unsafe { (self.api.observe_property)(self.handle, 0, n.as_ptr(), format) };
        self.check(rc, &format!("observe {name}"))
    }

    /// # Safety
    /// `data` must stay valid until the callback is cleared or mpv is destroyed.
    pub unsafe fn set_wakeup_callback(&self, cb: Option<Callback>, data: *mut c_void) {
        (self.api.set_wakeup_callback)(self.handle, cb, data);
    }

    /// Non-blocking: returns the next queued event, or None when the queue is empty.
    pub fn poll_event(&self) -> Option<Event> {
        unsafe {
            let ev = (self.api.wait_event)(self.handle, 0.0);
            if ev.is_null() {
                return None;
            }
            let ev = &*ev;
            Some(match ev.event_id {
                EVENT_NONE => return None,
                EVENT_SHUTDOWN => Event::Shutdown,
                EVENT_FILE_LOADED => Event::FileLoaded,
                EVENT_PLAYBACK_RESTART => Event::PlaybackRestart,
                EVENT_END_FILE if !ev.data.is_null() => {
                    let e = &*(ev.data as *const RawEventEndFile);
                    Event::EndFile { reason: e.reason, error: e.error }
                }
                EVENT_PROPERTY_CHANGE => {
                    let p = &*(ev.data as *const RawEventProperty);
                    let name = CStr::from_ptr(p.name).to_string_lossy().into_owned();
                    let value = if p.data.is_null() {
                        PropValue::None
                    } else {
                        match p.format {
                            FORMAT_DOUBLE => PropValue::Double(*(p.data as *const f64)),
                            FORMAT_FLAG => PropValue::Flag(*(p.data as *const c_int) != 0),
                            FORMAT_STRING => PropValue::Str(
                                CStr::from_ptr(*(p.data as *const *const c_char))
                                    .to_string_lossy()
                                    .into_owned(),
                            ),
                            _ => PropValue::None,
                        }
                    };
                    Event::Property { name, value }
                }
                _ => {
                    let _ = (ev.error, ev.reply_userdata);
                    Event::Other
                }
            })
        }
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        unsafe { (self.api.terminate_destroy)(self.handle) };
    }
}

/// mpv's OpenGL renderer. Must only be used on the thread that owns the GL
/// context, and must be dropped before the `Mpv` it came from.
pub struct RenderContext {
    api: &'static Api,
    ctx: *mut c_void,
}

impl RenderContext {
    /// # Safety
    /// The GL context must be current, and `proc_ctx` must stay valid while
    /// mpv resolves GL functions (during this call).
    pub unsafe fn new(mpv: &Mpv, get_proc: GetProcFn, proc_ctx: *mut c_void) -> Result<Self> {
        let mut init = OpenGlInitParams { get_proc_address: get_proc, get_proc_address_ctx: proc_ctx };
        let mut params = [
            RenderParam { kind: RENDER_PARAM_API_TYPE, data: c"opengl".as_ptr() as *mut c_void },
            RenderParam { kind: RENDER_PARAM_OPENGL_INIT_PARAMS, data: &mut init as *mut _ as *mut c_void },
            RenderParam { kind: RENDER_PARAM_INVALID, data: ptr::null_mut() },
        ];
        let mut ctx = ptr::null_mut();
        let rc = (mpv.api.render_create)(&mut ctx, mpv.handle, params.as_mut_ptr());
        mpv.check(rc, "mpv_render_context_create")?;
        Ok(Self { api: mpv.api, ctx })
    }

    /// # Safety
    /// `data` must stay valid until this RenderContext is dropped.
    pub unsafe fn set_update_callback(&self, cb: Option<Callback>, data: *mut c_void) {
        (self.api.render_set_update_callback)(self.ctx, cb, data);
    }

    /// True when mpv has a new video frame to draw.
    pub fn needs_frame(&self) -> bool {
        unsafe { (self.api.render_update)(self.ctx) & RENDER_UPDATE_FRAME != 0 }
    }

    /// Draw the current frame into an FBO.
    ///
    /// `flip_y = 0`: mpv writes the top image row at GL row 0, which is
    /// exactly what egui expects when it samples the texture (v=0 is the top).
    ///
    /// # Safety
    /// The GL context must be current and `fbo` must be a complete framebuffer.
    pub unsafe fn render(&self, fbo: i32, w: i32, h: i32) {
        let mut target = OpenGlFbo { fbo, w, h, internal_format: 0 };
        let mut flip: c_int = 0;
        // Don't wait for the frame's display time. By default mpv's render
        // sleeps until then, which on our UI thread pinned the whole window
        // to the video's frame rate (39 ms of every 42 ms frame asleep at
        // 24 fps; a wall did it once per pane, one after another: a 12-pane
        // wall ran at 24 fps, now 60). We draw
        // into a texture that egui shows on its own next present anyway,
        // and mpv asks for a redraw when the next frame is due.
        let mut block: c_int = 0;
        let mut params = [
            RenderParam { kind: RENDER_PARAM_OPENGL_FBO, data: &mut target as *mut _ as *mut c_void },
            RenderParam { kind: RENDER_PARAM_FLIP_Y, data: &mut flip as *mut _ as *mut c_void },
            RenderParam { kind: RENDER_PARAM_BLOCK_FOR_TARGET_TIME, data: &mut block as *mut _ as *mut c_void },
            RenderParam { kind: RENDER_PARAM_INVALID, data: ptr::null_mut() },
        ];
        (self.api.render_render)(self.ctx, params.as_mut_ptr());
    }
}

impl Drop for RenderContext {
    fn drop(&mut self) {
        unsafe {
            (self.api.render_set_update_callback)(self.ctx, None, ptr::null_mut());
            (self.api.render_free)(self.ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_player_is_locked_down() {
        let has = |k: &str, v: &str| LOCKDOWN.contains(&(k, v));
        assert!(has("config", "no") && has("load-scripts", "no") && has("ytdl", "no") && has("access-references", "no"));
        assert!(LOCKDOWN.iter().any(|(k, v)| *k == "demuxer-lavf-o" && *v == "protocol_whitelist=file"));
        // Only scripting may be missing from a build; the rest must take.
        assert_eq!(LOCKDOWN_OPTIONAL, ["load-scripts", "ytdl"]);
    }

    /// Needs libmpv: the options really are accepted and in effect.
    #[test]
    #[ignore]
    fn libmpv_takes_the_lockdown() {
        let m = Mpv::new().unwrap();
        m.set_option("vo", "null").unwrap();
        m.set_option("ao", "null").unwrap();
        m.initialize().unwrap();
        assert_eq!(m.get_property("access-references").as_deref(), Some("no"));
        assert_eq!(m.get_property("config").as_deref(), Some("no"));
        assert_eq!(m.get_property("demuxer-lavf-o").as_deref(), Some("protocol_whitelist=file"));
        assert_ne!(m.get_property("ytdl").as_deref(), Some("yes"));
        assert_ne!(m.get_property("load-scripts").as_deref(), Some("yes"));
    }
}
