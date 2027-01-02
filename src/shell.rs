//! The operating system's own file features: opening files, the real
//! right-click menu (with every shell extension installed), Properties,
//! "Open with", the clipboard Explorer uses, and Explorer's thumbnails.
//!
//! On Windows these go through the Win32 shell. Elsewhere they fall back to
//! xdg-open and friends, or report that they aren't available.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};

/// What happened in a native right-click menu.
#[derive(Debug, PartialEq, Eq)]
pub enum MenuOutcome {
    /// The shell ran the command itself (open, cut, share, 7-Zip, ...).
    Done(String),
    /// The user picked Rename: trees renames in place.
    Rename,
    /// The user picked Delete: trees recycles (so Undo works).
    Delete,
    Cancelled,
    /// trees' own item at the top of the menu.
    AskClaude,
    /// trees' "Tags…" item: open the tag picker.
    Tags,
    /// trees' folder items: Tree map, Open whole subtree, Analyze.
    TreeMap,
    Subtree,
    Analyze,
    /// trees' "Compression estimate" item.
    Compress,
    /// trees' "Copy share link" item.
    ShareLink,
    /// trees' "Send to trees" submenu: the device at this index.
    SendTo(usize),
    /// "Send to trees" while sharing is off.
    ShareOff,
    /// No native menu here; show trees' own.
    Unsupported,
}

/// Open with the default app (like double-clicking in Explorer).
pub fn open(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        win::shell_execute("open", path, None)
    }
    #[cfg(not(windows))]
    {
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        Command::new(opener).arg(path).spawn()?;
        Ok(())
    }
}

/// Open the folder in the system file manager with the item selected.
pub fn reveal_in_system(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", path.display())).spawn()?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let dir = if path.is_dir() { path } else { path.parent().unwrap_or(path) };
        open(dir)
    }
}

/// A terminal window in `dir`.
pub fn open_terminal(dir: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x10;
        if Command::new("wt.exe").arg("-d").arg(dir).spawn().is_ok() {
            return Ok(());
        }
        Command::new("cmd.exe").arg("/K").current_dir(dir).creation_flags(CREATE_NEW_CONSOLE).spawn()?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        for (prog, args) in [
            ("x-terminal-emulator", vec![]),
            ("gnome-terminal", vec!["--working-directory".to_string(), dir.display().to_string()]),
            ("konsole", vec!["--workdir".to_string(), dir.display().to_string()]),
            ("xterm", vec![]),
        ] {
            if Command::new(prog).args(&args).current_dir(dir).spawn().is_ok() {
                return Ok(());
            }
        }
        Err(anyhow!("no terminal found"))
    }
}

/// scrub, if it's installed: plays the file with seek-bar previews.
pub fn scrub_exe() -> Option<PathBuf> {
    if cfg!(windows) {
        let mut c = Vec::new();
        if let Some(l) = std::env::var_os("LOCALAPPDATA") {
            c.push(PathBuf::from(l).join("Programs").join("scrub").join("scrub.exe"));
        }
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            c.push(PathBuf::from(pf).join("scrub").join("scrub.exe"));
        }
        c.into_iter().find(|p| p.exists())
    } else {
        std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|d| d.join("scrub")).find(|p| p.exists()))
    }
}

pub fn open_in_scrub(path: &Path) -> Result<()> {
    let exe = scrub_exe().ok_or_else(|| anyhow!("scrub isn't installed"))?;
    Command::new(exe).arg(path).spawn()?;
    Ok(())
}

pub fn open_recycle_bin() -> Result<()> {
    #[cfg(windows)]
    {
        Command::new("explorer.exe").arg("shell:RecycleBinFolder").spawn()?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let p = dirs::data_dir().ok_or_else(|| anyhow!("no data dir"))?.join("Trash").join("files");
        open(&p)
    }
}

/// Where the trash's files are, if trees can browse it directly (Linux).
pub fn trash_folder() -> Option<PathBuf> {
    if cfg!(windows) {
        None
    } else {
        dirs::data_dir().map(|d| d.join("Trash").join("files")).filter(|p| p.is_dir())
    }
}

/// The "Open with" chooser. Windows only.
pub fn open_with(hwnd: isize, path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        win::open_with(hwnd, path)
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, path);
        Err(anyhow!("not available here"))
    }
}

/// The Properties dialog for one or more items (the shell's own on Windows).
pub fn properties(hwnd: isize, paths: &[PathBuf]) -> Result<()> {
    #[cfg(windows)]
    {
        win::invoke_verb(hwnd, paths, "properties")
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, paths);
        Err(anyhow!("not available here"))
    }
}

/// What the right-click menu offers for home-network sharing (one file).
#[derive(Default)]
pub struct ShareItems {
    pub on: bool,
    /// Other trees found on the network, by name.
    pub devices: Vec<String>,
}

/// More items than this get trees' own menu: the shell builds an ID list and
/// a data object per item and runs every extension's handler over all of them
/// on the UI thread (Ctrl+A on 100k search results froze the app, BUGS-wed #8).
pub const NATIVE_MENU_MAX: usize = 500;

/// All of `paths` sit directly in the same folder (letter case ignored on Windows).
pub fn same_folder(paths: &[PathBuf]) -> bool {
    let key = |p: &PathBuf| {
        let s = p.parent().map(|d| d.to_string_lossy().trim_end_matches(['\\', '/']).to_string()).unwrap_or_default();
        if cfg!(windows) { s.replace('/', "\\").to_lowercase() } else { s }
    };
    let mut it = paths.iter().map(key);
    match it.next() {
        Some(first) => it.all(|k| k == first),
        None => true,
    }
}

/// Whether the shell's own menu can show these items correctly and cheaply.
/// The shell menu is built from one parent folder: items from several folders
/// (a search) would be resolved inside the first one's folder, so its verbs
/// (Copy, Send to, 7-Zip, shredders...) would act on the wrong files.
pub fn native_menu_ok(paths: &[PathBuf]) -> bool {
    !paths.is_empty() && paths.len() <= NATIVE_MENU_MAX && same_folder(paths)
}

/// The shell's right-click menu for these items at the mouse, or
/// `Unsupported` (use trees' own menu) when they span folders or are too many.
/// `extended` adds the Shift+right-click extras; `ours` puts trees' items on
/// top (when the Windows menu is the right-click menu, not "More options").
pub fn context_menu(hwnd: isize, paths: &[PathBuf], extended: bool, share: &ShareItems, ours: bool) -> MenuOutcome {
    if !native_menu_ok(paths) {
        return MenuOutcome::Unsupported;
    }
    #[cfg(windows)]
    {
        crate::crashlog::set_menu_phase(crate::crashlog::MenuPhase::Building);
        let out = win::context_menu(hwnd, paths, None, extended, share, ours);
        crate::crashlog::set_menu_phase(crate::crashlog::MenuPhase::None);
        out
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, paths, extended, share, ours);
        MenuOutcome::Unsupported
    }
}

/// Run one of the Windows menu's commands by its verb (a verb pinned to
/// trees' menu). Same limits as the menu itself.
pub fn run_verb(hwnd: isize, paths: &[PathBuf], verb: &str) -> Result<()> {
    if !native_menu_ok(paths) {
        return Err(anyhow!("Windows' menu can't act on items from several folders at once"));
    }
    #[cfg(windows)]
    {
        crate::crashlog::set_menu_phase(crate::crashlog::MenuPhase::Invoking);
        let r = win::invoke_verb(hwnd, paths, verb);
        crate::crashlog::set_menu_phase(crate::crashlog::MenuPhase::None);
        r
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, verb);
        Err(anyhow!("not available here"))
    }
}

/// Verbs trees handles itself (or that point back at trees), so they aren't
/// offered for pinning: Rename and Delete go through trees (undo works).
const OWN_VERBS: [&str; 4] = ["rename", "delete", "trees", "sift"];

/// Commands seen in Windows menus this session, as (verb, label), for the
/// "pin to trees' menu" list. Only those with a canonical verb can be pinned.
static SEEN_VERBS: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

pub fn note_verb(verb: &str, label: &str) {
    if verb.is_empty() || OWN_VERBS.iter().any(|v| v.eq_ignore_ascii_case(verb)) {
        return;
    }
    let label = crate::ctxmenu::clean_label(label);
    if label.is_empty() {
        return;
    }
    let mut seen = SEEN_VERBS.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.iter().any(|(v, _)| v == verb) && seen.len() < 300 {
        seen.push((verb.to_string(), label));
    }
}

pub fn seen_verbs() -> Vec<(String, String)> {
    SEEN_VERBS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// A verb that points back at trees, or at sift (trees' old name): not shown
/// in trees' copy of the Windows menu.
pub fn is_own_verb(verb: &str) -> bool {
    verb.eq_ignore_ascii_case("trees") || verb.eq_ignore_ascii_case("sift")
}

/// More than this many items aren't dragged out to other apps (the shell
/// builds an ID list per item on the UI thread).
pub const DRAG_OUT_MAX: usize = 5000;

/// Hand files to Windows' drag and drop, so they can be dropped on
/// Explorer, the desktop, a browser's upload box, Discord... Runs until the
/// drop or Esc. Returns the drop effect (0 = cancelled). Windows only.
pub fn drag_out(hwnd: isize, paths: &[PathBuf]) -> Result<u32> {
    if paths.is_empty() || paths.len() > DRAG_OUT_MAX {
        return Err(anyhow!("can't drag {} items out at once", paths.len()));
    }
    #[cfg(windows)]
    {
        // Asking the shell for the files' data is work; the drag itself waits
        // for the person.
        crate::crashlog::set_menu_phase(crate::crashlog::MenuPhase::Building);
        let r = win::drag_out(hwnd, paths);
        crate::crashlog::set_menu_phase(crate::crashlog::MenuPhase::None);
        r
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        Err(anyhow!("not available here"))
    }
}

/// The mouse is over something other than trees' window (another app, the
/// desktop, the taskbar), even if trees' window is behind it.
pub fn pointer_outside_window(hwnd: isize) -> bool {
    #[cfg(windows)]
    {
        hwnd != 0 && win::pointer_outside_window(hwnd)
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        false
    }
}

/// An "Open in sift" entry left in Explorer's menu by sift (trees' old
/// name): its command runs sift.exe.
pub fn is_stale_sift_command(cmd: &str) -> bool {
    let c = cmd.to_ascii_lowercase().replace('/', "\\");
    c.contains("\\sift.exe") || c.trim_start_matches('"').starts_with("sift.exe")
}

/// Remove the current user's stale "Open in sift" entries (hunt A B3: they
/// outlived the rename when trees was installed for all users, or never by
/// the installer). Only keys whose command runs sift.exe. Returns how many.
pub fn remove_stale_sift_verbs() -> usize {
    #[cfg(windows)]
    {
        win::remove_stale_sift_verbs()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// The menu for a folder's empty space (New ›, Paste, Properties...).
pub fn background_menu(hwnd: isize, dir: &Path, extended: bool) -> MenuOutcome {
    #[cfg(windows)]
    {
        crate::crashlog::set_menu_phase(crate::crashlog::MenuPhase::Building);
        let out = win::context_menu(hwnd, &[], Some(dir), extended, &ShareItems::default(), false);
        crate::crashlog::set_menu_phase(crate::crashlog::MenuPhase::None);
        out
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, dir, extended);
        MenuOutcome::Unsupported
    }
}

/// Put files on the system clipboard the way Explorer does, so they paste
/// into Explorer, mail, chat apps...
pub fn clipboard_set(hwnd: isize, paths: &[PathBuf], cut: bool) -> bool {
    #[cfg(windows)]
    {
        win::clipboard_set(hwnd, paths, cut).is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, paths, cut);
        false
    }
}

/// Whether files copied in any program are waiting on the clipboard. Cheap
/// enough to ask every frame (the clipboard isn't opened).
pub fn clipboard_has_files() -> bool {
    #[cfg(windows)]
    {
        // SAFETY: takes a format number, no pointers.
        unsafe { windows::Win32::System::DataExchange::IsClipboardFormatAvailable(windows::Win32::System::Ole::CF_HDROP.0 as u32) }.is_ok()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Files on the system clipboard and whether they were cut.
pub fn clipboard_get(hwnd: isize) -> Option<(Vec<PathBuf>, bool)> {
    #[cfg(windows)]
    {
        win::clipboard_get(hwnd)
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        None
    }
}

/// Explorer's own picture for a file (a real thumbnail when there is one,
/// else its icon), as RGBA, premultiplied when `.3` is true. Windows only.
/// `cached_only`: just a thumbnail Windows already has, without reading the
/// file (online-only files would be downloaded to make one).
pub fn thumbnail(path: &Path, px: u32, cached_only: bool) -> Option<(u32, u32, Vec<u8>, bool)> {
    #[cfg(windows)]
    {
        win::thumbnail(path, px, cached_only)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, px, cached_only);
        None
    }
}

/// Whether the top folder `root` is a drive of this PC, not on the network.
/// Asks Windows, not the drive.
pub fn in_this_pc(root: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let Some(Component::Prefix(p)) = root.components().next() else { return false };
        let (Prefix::Disk(d) | Prefix::VerbatimDisk(d)) = p.kind() else { return false };
        const DRIVE_REMOTE: u32 = 4;
        // SAFETY: a null-terminated string that outlives the call.
        unsafe { windows::Win32::Storage::FileSystem::GetDriveTypeW(&windows::core::HSTRING::from(format!("{}:\\", d as char))) != DRIVE_REMOTE }
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        true
    }
}

/// A video's length from the shell's property store (no decoding). Windows only.
pub fn media_duration(path: &Path) -> Option<f64> {
    #[cfg(windows)]
    {
        win::media_duration(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

/// Make COM usable on this thread (shell thumbnails need an STA). Harmless elsewhere.
pub fn init_thread() {
    #[cfg(windows)]
    win::init_thread();
}

#[derive(Clone, Debug)]
pub struct Drive {
    pub mount: PathBuf,
    pub label: String,
    pub total: u64,
    pub free: u64,
    pub removable: bool,
    /// The shared folder a network drive leads to (`\\server\share`).
    pub share: Option<String>,
    /// Another network drive above it in the list on the same disk: its name.
    /// Their space is one space, so it's shown there only.
    pub same_as: Option<String>,
    /// Whether it says how big it is. Only a network drive may not.
    pub reach: Reach,
}

/// What's known about another computer's disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Asked, no answer yet.
    Asking,
    /// It answers, with or without a size.
    Here,
    /// Off, asleep or out of reach.
    Away,
}

impl Drive {
    /// How full it is, 0 to 1. None while a network drive hasn't said, and
    /// when that's shown at another drive already.
    pub fn used(&self) -> Option<f32> {
        (self.total > 0 && self.same_as.is_none()).then(|| 1.0 - self.free as f32 / self.total as f32)
    }

    /// For lists of drives: a disk's space is given once.
    pub fn space_text(&self) -> String {
        match &self.same_as {
            Some(other) => format!("Same disk as {other}"),
            None => self.free_text(),
        }
    }

    /// For one drive by itself.
    pub fn free_text(&self) -> String {
        match self.reach {
            Reach::Away => return "Not answering right now".into(),
            Reach::Asking => return "Asking for its size…".into(),
            Reach::Here if self.total == 0 => return "Size not known".into(),
            Reach::Here => {}
        }
        format!("{} free of {}", crate::entries::human_size(self.free), crate::entries::human_size(self.total))
    }
}

/// Where a search of the whole PC looks: not on network drives, where it
/// would read every folder over the network.
pub fn search_roots(drives: &[Drive]) -> Vec<PathBuf> {
    drives.iter().filter(|d| d.share.is_none()).map(|d| d.mount.clone()).collect()
}

/// A network drive's name: the shared folder's, as `\\server\share` ends in.
#[cfg_attr(not(windows), allow(dead_code))]
fn share_label(letter: &str, share: &str) -> String {
    match share.trim_end_matches('\\').rsplit('\\').next() {
        Some(name) if !name.is_empty() => format!("{name} ({letter})"),
        _ => format!("Network drive ({letter})"),
    }
}

/// Two shared folders of one computer are often on one disk, which then gets
/// counted twice. Windows doesn't say so: it shows in the same size and the
/// same free space (a little apart if something was written in between).
#[cfg_attr(not(windows), allow(dead_code))]
fn mark_same_disk(v: &mut [Drive]) {
    let server = |d: &Drive| d.share.as_ref().and_then(|s| s.trim_start_matches('\\').split('\\').next().map(str::to_lowercase)).filter(|s| !s.is_empty());
    for i in 1..v.len() {
        let (above, rest) = v.split_at_mut(i);
        let d = &mut rest[0];
        let twin = above.iter().find(|o| o.same_as.is_none() && d.total > 0 && o.total == d.total && o.free.abs_diff(d.free) <= d.total / 1000 && server(o).is_some() && server(o) == server(d));
        d.same_as = twin.map(|o| o.label.clone());
    }
}

/// Network drives by letter ("Y:") and shared folder, with their sizes.
#[cfg_attr(not(windows), allow(dead_code))]
fn listed(letters: Vec<(String, String)>, sizes: &Arc<Sizes>) -> Vec<Drive> {
    let mut v: Vec<Drive> = letters
        .into_iter()
        .map(|(letter, share)| {
            let root = format!("{letter}\\");
            let (reach, total, free) = sizes.of(&root);
            Drive { label: share_label(&letter, &share), mount: root.into(), total, free, removable: false, share: Some(share), same_as: None, reach }
        })
        .collect();
    mark_same_disk(&mut v);
    v
}

/// Whether it answers, its size, its free space.
type Answer = (Reach, u64, u64);

#[derive(Default)]
struct Asked {
    last: Option<Answer>,
    /// When it last answered or was asked.
    at: Option<Instant>,
    /// Being asked since.
    since: Option<Instant>,
    /// Questions given up on since then.
    lost: u32,
    /// The number of the last question, and of the last one answered.
    asked: u64,
    answered: u64,
}

/// The sizes of network drives. A computer that's off answers after half a
/// minute or never, so each drive is asked on a thread.
#[cfg_attr(not(windows), allow(dead_code))]
struct Sizes {
    ask: Box<dyn Fn(&str) -> Answer + Send + Sync>,
    known: Mutex<HashMap<String, Asked>>,
    answer: Condvar,
    /// How long the list waits for a drive it hasn't asked before.
    wait: Duration,
    /// No answer for this long: it's away. A sleeping disk needs some seconds.
    patience: Duration,
    /// The list is read every few seconds; drives aren't asked that often.
    again: Duration,
    /// A question without an answer for this long is asked anew: it may never
    /// get one, also when the computer is back. Windows gives up sooner itself.
    lost: Duration,
    /// The longest between two of those.
    most: Duration,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Sizes {
    fn new(ask: impl Fn(&str) -> Answer + Send + Sync + 'static) -> Arc<Sizes> {
        Arc::new(Sizes {
            ask: Box::new(ask),
            known: Default::default(),
            answer: Condvar::new(),
            wait: Duration::from_millis(300),
            patience: Duration::from_secs(10),
            again: Duration::from_secs(30),
            lost: Duration::from_secs(60),
            most: Duration::from_secs(30 * 60),
        })
    }

    fn of(self: &Arc<Self>, root: &str) -> Answer {
        let mut g = self.known.lock().unwrap_or_else(|e| e.into_inner());
        let a = g.entry(root.to_string()).or_default();
        let first = a.last.is_none() && a.since.is_none();
        let due = match a.since {
            None => a.at.is_none_or(|t| t.elapsed() > self.again),
            // Each time twice as long: those that never answer keep their thread.
            Some(_) => a.at.is_none_or(|t| t.elapsed() > (self.lost * (1 << a.lost.min(16))).min(self.most)),
        };
        if due {
            let (me, r, n) = (self.clone(), root.to_string(), a.asked + 1);
            let ask = move || {
                let said = (me.ask)(&r);
                let mut g = me.known.lock().unwrap_or_else(|e| e.into_inner());
                let a = g.entry(r).or_default();
                // Not if a later question was answered already.
                if n > a.answered {
                    *a = Asked { last: Some(said), at: Some(Instant::now()), since: None, lost: 0, asked: a.asked, answered: n };
                    me.answer.notify_all();
                }
            };
            // No thread to be had: the next time the list is read, then.
            if std::thread::Builder::new().name("trees-drive-size".into()).spawn(ask).is_ok() {
                a.lost += u32::from(a.since.is_some());
                a.asked = n;
                a.at = Some(Instant::now());
                a.since = a.since.or(a.at);
            }
        }
        if first {
            g = self.answer.wait_timeout_while(g, self.wait, |g| g[root].last.is_none()).unwrap_or_else(|e| e.into_inner()).0;
        }
        let a = &g[root];
        if a.since.is_some_and(|t| t.elapsed() > self.patience) {
            return (Reach::Away, 0, 0);
        }
        a.last.unwrap_or((Reach::Asking, 0, 0))
    }
}

/// Every drive letter there is, also those that aren't in `drives`: one made
/// with subst, or a card reader without a card.
pub fn letters() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let there = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
        (0..26u8).filter(|i| there & (1 << i) != 0).map(|i| PathBuf::from(format!("{}:\\", (b'A' + i) as char))).collect()
    }
    #[cfg(not(windows))]
    Vec::new()
}

/// Drives worth showing: fixed and removable disks with a size, and network
/// drives; on Linux only real mounts (not /boot, snaps or system bind mounts).
pub fn drives() -> Vec<Drive> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let mut v: Vec<Drive> = disks
        .list()
        .iter()
        .filter(|d| d.total_space() > 0)
        .filter(|d| {
            let m = d.mount_point().to_string_lossy();
            cfg!(windows) || m == "/" || m.starts_with("/home") || m.starts_with("/media") || m.starts_with("/mnt") || m.starts_with("/run/media")
        })
        .map(|d| {
            let m = d.mount_point().to_path_buf();
            let name = d.name().to_string_lossy().into_owned();
            let ms = m.to_string_lossy().trim_end_matches('\\').to_string();
            let label = if cfg!(windows) {
                if name.is_empty() { format!("Local Disk ({ms})") } else { format!("{name} ({ms})") }
            } else if ms == "/" {
                "Computer".to_string()
            } else {
                m.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(ms)
            };
            Drive { mount: m, label, total: d.total_space(), free: d.available_space(), removable: d.is_removable(), share: None, same_as: None, reach: Reach::Here }
        })
        .collect();
    #[cfg(windows)]
    v.extend(win::network_drives());
    v.sort_by(|a, b| a.mount.cmp(&b.mount));
    v.dedup_by(|a, b| a.mount == b.mount);
    v
}

#[cfg(windows)]
mod win {
    /// Drive letters that lead to another computer. Only their size needs the
    /// other computer, and one that's off answers after half a minute or
    /// never: it's asked on a thread, and the list doesn't wait for it long.
    pub fn network_drives() -> Vec<super::Drive> {
        use windows::Win32::NetworkManagement::WNet::WNetGetConnectionW;
        use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
        const DRIVE_REMOTE: u32 = 4;
        let letters = unsafe { GetLogicalDrives() };
        let mut v = Vec::new();
        for i in (0..26u8).filter(|i| letters & (1 << i) != 0) {
            let letter = format!("{}:", (b'A' + i) as char);
            let root = format!("{letter}\\");
            if unsafe { GetDriveTypeW(&HSTRING::from(&root)) } != DRIVE_REMOTE {
                continue;
            }
            let mut buf = [0u16; 1024];
            let mut n = buf.len() as u32;
            let r = unsafe { WNetGetConnectionW(&HSTRING::from(&letter), Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut n) };
            let share = if r.is_ok() { String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(0)]) } else { String::new() };
            v.push((letter, share));
        }
        static SIZES: std::sync::OnceLock<std::sync::Arc<super::Sizes>> = std::sync::OnceLock::new();
        super::listed(v, SIZES.get_or_init(|| super::Sizes::new(ask)))
    }

    fn ask(root: &str) -> super::Answer {
        use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let (mut total, mut free) = (0, 0);
        match unsafe { GetDiskFreeSpaceExW(&HSTRING::from(root), Some(&mut free), Some(&mut total), None) } {
            Ok(()) => (super::Reach::Here, total, free),
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => (super::Reach::Here, 0, 0),
            Err(_) => (super::Reach::Away, 0, 0),
        }
    }

    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    use anyhow::{anyhow, bail, Result};
    use windows::core::{Interface, HSTRING, PCSTR, PCWSTR, PSTR};
    use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData};
    use windows::Win32::Foundation::GlobalFree;
    /// SEE_MASK_UNICODE; not exported under this name by the windows crate.
    const CMIC_MASK_UNICODE: u32 = 0x0000_4000;
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::CF_HDROP;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        DefSubclassProc, DragQueryFileW, ILFindLastID, IContextMenu, IContextMenu2, IContextMenu3, IShellFolder, IShellItemImageFactory, RemoveWindowSubclass,
        SHBindToParent, SHCreateItemFromParsingName, SHGetDesktopFolder, SHOpenWithDialog, SHParseDisplayName, SetWindowSubclass, ShellExecuteW, CMF_CANRENAME,
        CMF_EXTENDEDVERBS, CMF_NORMAL, CMIC_MASK_PTINVOKE, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX, DROPFILES, GCS_VERBW, HDROP,
        OAIF_ALLOW_REGISTRATION, OAIF_EXEC, OAIF_REGISTER_EXT, OPENASINFO, SIIGBF_BIGGERSIZEOK, SIIGBF_INCACHEONLY, SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreatePopupMenu, DestroyMenu, GetCursorPos, SetForegroundWindow, TrackPopupMenuEx, SW_SHOWNORMAL, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_DRAWITEM,
        WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR,
    };

    use super::MenuOutcome;

    pub fn init_thread() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
    }

    fn hwnd_of(h: isize) -> HWND {
        HWND(h as *mut _)
    }

    pub fn shell_execute(verb: &str, path: &Path, params: Option<&str>) -> Result<()> {
        let v = HSTRING::from(verb);
        let f = HSTRING::from(path.as_os_str());
        let p = params.map(HSTRING::from);
        let dir = path.parent().map(|d| HSTRING::from(d.as_os_str()));
        let r = unsafe {
            ShellExecuteW(
                None,
                &v,
                &f,
                p.as_ref().map(|p| PCWSTR(p.as_ptr())).unwrap_or(PCWSTR::null()),
                dir.as_ref().map(|d| PCWSTR(d.as_ptr())).unwrap_or(PCWSTR::null()),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecute reports success with a value above 32.
        if r.0 as isize > 32 {
            Ok(())
        } else {
            Err(anyhow!("Windows couldn't open {} (error {})", path.display(), r.0 as isize))
        }
    }

    pub fn open_with(hwnd: isize, path: &Path) -> Result<()> {
        let f = HSTRING::from(path.as_os_str());
        let info = OPENASINFO { pcszFile: PCWSTR(f.as_ptr()), pcszClass: PCWSTR::null(), oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_REGISTER_EXT | OAIF_EXEC };
        unsafe { SHOpenWithDialog(Some(hwnd_of(hwnd)), &info)? };
        Ok(())
    }

    /// Absolute PIDLs for paths; freed on drop.
    struct Pidls(Vec<*mut ITEMIDLIST>);
    impl Drop for Pidls {
        fn drop(&mut self) {
            for p in &self.0 {
                unsafe { CoTaskMemFree(Some(*p as *const _)) };
            }
        }
    }

    fn pidls(paths: &[PathBuf]) -> Result<Pidls> {
        let mut out = Pidls(Vec::new());
        for p in paths {
            let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
            unsafe { SHParseDisplayName(&HSTRING::from(p.as_os_str()), None, &mut pidl, 0, None)? };
            out.0.push(pidl);
        }
        Ok(out)
    }

    /// The IContextMenu for some items in one folder, or for a folder's background.
    fn menu_for(hwnd: HWND, paths: &[PathBuf], background: Option<&Path>) -> Result<(IContextMenu, Pidls)> {
        unsafe {
            if let Some(dir) = background {
                let ids = pidls(&[dir.to_path_buf()])?;
                let desktop = SHGetDesktopFolder()?;
                let folder: IShellFolder = desktop.BindToObject(ids.0[0], None)?;
                let cm: IContextMenu = folder.CreateViewObject(hwnd)?;
                return Ok((cm, ids));
            }
            if paths.is_empty() {
                bail!("nothing selected");
            }
            let ids = pidls(paths)?;
            let folder: IShellFolder = SHBindToParent(ids.0[0], None)?;
            let children: Vec<*const ITEMIDLIST> = ids.0.iter().map(|p| ILFindLastID(*p) as *const _).collect();
            let cm: IContextMenu = folder.GetUIObjectOf(hwnd, &children, None)?;
            Ok((cm, ids))
        }
    }

    thread_local! {
        /// The menu being shown, so its submenus ("Open with", "Send to",
        /// "New") can fill themselves in while TrackPopupMenu runs.
        static ACTIVE: RefCell<Option<(Option<IContextMenu3>, Option<IContextMenu2>)>> = const { RefCell::new(None) };
    }

    unsafe extern "system" fn subclass(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
        if matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR) {
            let handled = ACTIVE.with(|a| {
                let a = a.borrow();
                let Some((cm3, cm2)) = a.as_ref() else { return None };
                if let Some(cm3) = cm3 {
                    let mut res = LRESULT(0);
                    if unsafe { cm3.HandleMenuMsg2(msg, wp, lp, Some(&mut res)) }.is_ok() {
                        return Some(res);
                    }
                } else if let Some(cm2) = cm2 {
                    if unsafe { cm2.HandleMenuMsg(msg, wp, lp) }.is_ok() {
                        return Some(LRESULT(0));
                    }
                }
                None
            });
            if let Some(r) = handled {
                return r;
            }
        }
        unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
    }

    fn verb_of(cm: &IContextMenu, id: u32) -> String {
        let mut buf = [0u16; 256];
        let ok = unsafe { cm.GetCommandString(id as usize, GCS_VERBW, None, PSTR(buf.as_mut_ptr() as *mut u8), buf.len() as u32) }.is_ok();
        if !ok {
            return String::new();
        }
        let n = buf.iter().position(|c| *c == 0).unwrap_or(0);
        String::from_utf16_lossy(&buf[..n])
    }

    /// Drop repeated entries (two handlers adding the same command, hunt A
    /// B3) and the entries that point back at trees or sift, and note the
    /// verbs for pinning. Top level only; submenus are left as they are.
    unsafe fn tidy(menu: windows::Win32::UI::WindowsAndMessaging::HMENU, cm: &IContextMenu, first: u32) {
        use windows::Win32::UI::WindowsAndMessaging::{DeleteMenu, GetMenuItemCount, GetMenuItemInfoW, MENUITEMINFOW, MFT_SEPARATOR, MF_BYPOSITION, MIIM_FTYPE, MIIM_ID, MIIM_STRING, MIIM_SUBMENU};
        let n = GetMenuItemCount(Some(menu)).max(0) as u32;
        let mut items: Vec<(bool, String)> = Vec::new();
        let mut own: Vec<usize> = Vec::new();
        for pos in 0..n {
            let mut buf = [0u16; 260];
            let mut mii = MENUITEMINFOW {
                cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_FTYPE | MIIM_ID | MIIM_STRING | MIIM_SUBMENU,
                dwTypeData: windows::core::PWSTR(buf.as_mut_ptr()),
                cch: buf.len() as u32 - 1,
                ..Default::default()
            };
            if GetMenuItemInfoW(menu, pos, true, &mut mii).is_err() {
                items.push((false, String::new()));
                continue;
            }
            let sep = mii.fType.0 & MFT_SEPARATOR.0 != 0;
            let len = (mii.cch as usize).min(buf.len());
            let label = if sep { String::new() } else { String::from_utf16_lossy(&buf[..len]) };
            if !sep && mii.hSubMenu.is_invalid() && mii.wID >= first && mii.wID < 0x8000 {
                let verb = verb_of(cm, mii.wID - first);
                if super::is_own_verb(&verb) {
                    own.push(pos as usize);
                } else {
                    super::note_verb(&verb, &label);
                }
            }
            items.push((sep, label));
        }
        let mut gone = crate::ctxmenu::duplicate_positions(&items, &own);
        gone.sort_unstable_by(|a, b| b.cmp(a));
        for pos in gone {
            let _ = DeleteMenu(menu, pos as u32, MF_BYPOSITION);
        }
    }

    pub fn context_menu(hwnd: isize, paths: &[PathBuf], background: Option<&Path>, extended: bool, share: &super::ShareItems, ours: bool) -> MenuOutcome {
        let hwnd = hwnd_of(hwnd);
        let Ok((cm, _ids)) = menu_for(hwnd, paths, background) else { return MenuOutcome::Unsupported };
        unsafe {
            let Ok(menu) = CreatePopupMenu() else { return MenuOutcome::Unsupported };
            let mut flags = CMF_NORMAL | CMF_CANRENAME;
            if extended {
                flags |= CMF_EXTENDEDVERBS;
            }
            const FIRST: u32 = 1;
            if cm.QueryContextMenu(menu, 0, FIRST, 0x7FFF, flags).is_err() {
                let _ = DestroyMenu(menu);
                return MenuOutcome::Unsupported;
            }
            tidy(menu, &cm, FIRST);
            // trees' own items go first, above the shell's.
            const ASK_CLAUDE: u32 = 0x8001;
            const TAGS: u32 = 0x8002;
            const TREE_MAP: u32 = 0x8003;
            const SUBTREE: u32 = 0x8004;
            const ANALYZE: u32 = 0x8005;
            const COMPRESS: u32 = 0x8006;
            const SHARE_LINK: u32 = 0x8007;
            const SHARE_OFF: u32 = 0x8008;
            // "Send to trees" devices: SEND_TO + index.
            const SEND_TO: u32 = 0x8100;
            if background.is_none() && ours {
                use windows::Win32::UI::WindowsAndMessaging::{InsertMenuW, MF_BYPOSITION, MF_SEPARATOR, MF_STRING};
                // Inserted at the top one by one, so last first.
                let one_folder = paths.len() == 1 && paths[0].is_dir();
                let one_file = paths.len() == 1 && paths[0].is_file();
                let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_SEPARATOR, 0, PCWSTR::null());
                if one_file {
                    use windows::Win32::UI::WindowsAndMessaging::{AppendMenuW, MF_GRAYED, MF_POPUP};
                    // "Send to trees ›": the other trees on the network.
                    if let Ok(sub) = CreatePopupMenu() {
                        if !share.on {
                            let _ = AppendMenuW(sub, MF_STRING, SHARE_OFF as usize, windows::core::w!("Turn on sharing first (Tools menu)"));
                        } else if share.devices.is_empty() {
                            let _ = AppendMenuW(sub, MF_STRING | MF_GRAYED, 0, windows::core::w!("No other trees found yet"));
                        }
                        for (i, d) in share.devices.iter().enumerate().take(0xF0) {
                            let w: Vec<u16> = d.encode_utf16().chain(std::iter::once(0)).collect();
                            let _ = AppendMenuW(sub, MF_STRING, (SEND_TO + i as u32) as usize, PCWSTR(w.as_ptr()));
                        }
                        // The menu owns the submenu from here (destroyed with it).
                        let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_POPUP, sub.0 as usize, windows::core::w!("Send to trees"));
                    }
                    let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_STRING, SHARE_LINK as usize, windows::core::w!("Copy share link"));
                }
                let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_STRING, COMPRESS as usize, windows::core::w!("Compression estimate"));
                if one_folder {
                    let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_STRING, ANALYZE as usize, windows::core::w!("Analyze (what's using space)"));
                    let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_STRING, SUBTREE as usize, windows::core::w!("Open whole subtree"));
                    let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_STRING, TREE_MAP as usize, windows::core::w!("Tree map"));
                }
                let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_SEPARATOR, 0, PCWSTR::null());
                let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_STRING, TAGS as usize, windows::core::w!("Tags…"));
                let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_STRING, ASK_CLAUDE as usize, windows::core::w!("Ask Claude about this"));
            }
            ACTIVE.with(|a| *a.borrow_mut() = Some((cm.cast::<IContextMenu3>().ok(), cm.cast::<IContextMenu2>().ok())));
            let subclassed = SetWindowSubclass(hwnd, Some(subclass), 0x51F7, 0).as_bool();
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            crate::crashlog::set_menu_phase(crate::crashlog::MenuPhase::Open);
            let cmd = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_RIGHTBUTTON).0, pt.x, pt.y, hwnd, None).0 as u32;
            crate::crashlog::set_menu_phase(crate::crashlog::MenuPhase::Invoking);
            if subclassed {
                let _ = RemoveWindowSubclass(hwnd, Some(subclass), 0x51F7);
            }
            ACTIVE.with(|a| *a.borrow_mut() = None);
            let out = if cmd == ASK_CLAUDE {
                MenuOutcome::AskClaude
            } else if cmd == TAGS {
                MenuOutcome::Tags
            } else if cmd == TREE_MAP {
                MenuOutcome::TreeMap
            } else if cmd == SUBTREE {
                MenuOutcome::Subtree
            } else if cmd == ANALYZE {
                MenuOutcome::Analyze
            } else if cmd == COMPRESS {
                MenuOutcome::Compress
            } else if cmd == SHARE_LINK {
                MenuOutcome::ShareLink
            } else if cmd == SHARE_OFF {
                MenuOutcome::ShareOff
            } else if (SEND_TO..SEND_TO + 0xF0).contains(&cmd) {
                MenuOutcome::SendTo((cmd - SEND_TO) as usize)
            } else if cmd >= FIRST {
                let id = cmd - FIRST;
                let verb = verb_of(&cm, id);
                match verb.as_str() {
                    "rename" => MenuOutcome::Rename,
                    "delete" => MenuOutcome::Delete,
                    _ => {
                        let info = CMINVOKECOMMANDINFOEX {
                            cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                            fMask: CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE,
                            hwnd,
                            // MAKEINTRESOURCE: the command's offset, passed as a pointer value.
                            lpVerb: PCSTR(id as usize as *const u8),
                            lpVerbW: PCWSTR(id as usize as *const u16),
                            nShow: SW_SHOWNORMAL.0,
                            ptInvoke: pt,
                            ..Default::default()
                        };
                        let _ = cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO);
                        MenuOutcome::Done(verb)
                    }
                }
            } else {
                MenuOutcome::Cancelled
            };
            let _ = DestroyMenu(menu);
            out
        }
    }

    pub fn invoke_verb(hwnd: isize, paths: &[PathBuf], verb: &str) -> Result<()> {
        let hwnd = hwnd_of(hwnd);
        let (cm, _ids) = menu_for(hwnd, paths, None)?;
        unsafe {
            let menu = CreatePopupMenu()?;
            let _ = cm.QueryContextMenu(menu, 0, 1, 0x7FFF, CMF_NORMAL);
            let v = std::ffi::CString::new(verb).unwrap();
            let w = HSTRING::from(verb);
            let info = CMINVOKECOMMANDINFOEX {
                cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                fMask: CMIC_MASK_UNICODE,
                hwnd,
                lpVerb: PCSTR(v.as_ptr() as *const u8),
                lpVerbW: PCWSTR(w.as_ptr()),
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            let r = cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO);
            let _ = DestroyMenu(menu);
            r?;
        }
        Ok(())
    }

    fn drop_effect_format() -> u32 {
        unsafe { RegisterClipboardFormatW(&HSTRING::from("Preferred DropEffect")) }
    }

    unsafe fn global_with(bytes: &[u8]) -> Result<HGLOBAL> {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(h));
            bail!("GlobalLock failed");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(h);
        Ok(h)
    }

    pub fn clipboard_set(hwnd: isize, paths: &[PathBuf], cut: bool) -> Result<()> {
        // DROPFILES header, then the paths as UTF-16, each NUL-terminated,
        // with one more NUL at the end.
        let header = DROPFILES { pFiles: std::mem::size_of::<DROPFILES>() as u32, fWide: true.into(), ..Default::default() };
        let mut bytes = unsafe { std::slice::from_raw_parts(&header as *const _ as *const u8, std::mem::size_of::<DROPFILES>()) }.to_vec();
        for p in paths {
            for u in p.as_os_str().encode_wide_compat() {
                bytes.extend_from_slice(&u.to_le_bytes());
            }
            bytes.extend_from_slice(&[0, 0]);
        }
        bytes.extend_from_slice(&[0, 0]);
        // Explorer's convention: 5 (copy | link) for copy, 2 for move.
        let effect: u32 = if cut { 2 } else { 5 };
        unsafe {
            OpenClipboard(Some(hwnd_of(hwnd)))?;
            let r = (|| -> Result<()> {
                EmptyClipboard()?;
                let h = global_with(&bytes)?;
                SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(h.0)))?;
                let h2 = global_with(&effect.to_le_bytes())?;
                SetClipboardData(drop_effect_format(), Some(HANDLE(h2.0)))?;
                Ok(())
            })();
            let _ = CloseClipboard();
            r
        }
    }

    trait EncodeWide {
        fn encode_wide_compat(&self) -> Vec<u16>;
    }
    impl EncodeWide for std::ffi::OsStr {
        fn encode_wide_compat(&self) -> Vec<u16> {
            use std::os::windows::ffi::OsStrExt;
            self.encode_wide().collect()
        }
    }

    pub fn clipboard_get(hwnd: isize) -> Option<(Vec<PathBuf>, bool)> {
        unsafe {
            if IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_err() {
                return None;
            }
            OpenClipboard(Some(hwnd_of(hwnd))).ok()?;
            let out = (|| {
                let h = GetClipboardData(CF_HDROP.0 as u32).ok()?;
                let drop = HDROP(h.0);
                let n = DragQueryFileW(drop, u32::MAX, None);
                let mut paths = Vec::new();
                for i in 0..n {
                    let len = DragQueryFileW(drop, i, None) as usize;
                    let mut buf = vec![0u16; len + 1];
                    DragQueryFileW(drop, i, Some(&mut buf));
                    paths.push(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
                }
                let mut cut = false;
                if let Ok(h) = GetClipboardData(drop_effect_format()) {
                    let g = HGLOBAL(h.0);
                    let p = GlobalLock(g) as *const u32;
                    if !p.is_null() {
                        cut = *p & 2 != 0;
                        let _ = GlobalUnlock(g);
                    }
                }
                Some((paths, cut))
            })();
            let _ = CloseClipboard();
            out
        }
    }

    pub fn thumbnail(path: &Path, px: u32, cached_only: bool) -> Option<(u32, u32, Vec<u8>, bool)> {
        unsafe {
            let f: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).ok()?;
            let mut flags = SIIGBF_RESIZETOFIT | SIIGBF_BIGGERSIZEOK;
            if cached_only {
                flags |= SIIGBF_THUMBNAILONLY | SIIGBF_INCACHEONLY;
            }
            let hbmp: HBITMAP = f.GetImage(SIZE { cx: px as i32, cy: px as i32 }, flags).ok()?;
            let out = bitmap_rgba(hbmp);
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            out
        }
    }

    unsafe fn bitmap_rgba(hbmp: HBITMAP) -> Option<(u32, u32, Vec<u8>, bool)> {
        let mut bm = BITMAP::default();
        if GetObjectW(HGDIOBJ(hbmp.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _)) == 0 {
            return None;
        }
        let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
        if w <= 0 || h <= 0 {
            return None;
        }
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down rows
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let dc = CreateCompatibleDC(None);
        let got = GetDIBits(dc, hbmp, 0, h as u32, Some(buf.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
        let _ = DeleteDC(dc);
        if got == 0 {
            return None;
        }
        // BGRA → RGBA. Thumbnails often have no alpha at all (every byte 0):
        // then they're opaque. Icons carry premultiplied alpha.
        let has_alpha = buf.chunks_exact(4).any(|p| p[3] != 0);
        for p in buf.chunks_exact_mut(4) {
            p.swap(0, 2);
            if !has_alpha {
                p[3] = 255;
            }
        }
        Some((w as u32, h as u32, buf, has_alpha))
    }

    pub fn media_duration(path: &Path) -> Option<f64> {
        use windows::Win32::Storage::EnhancedStorage::PKEY_Media_Duration;
        use windows::Win32::System::Com::StructuredStorage::PropVariantToUInt64;
        use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreFromParsingName, GPS_DEFAULT};
        unsafe {
            let store: IPropertyStore = SHGetPropertyStoreFromParsingName(&HSTRING::from(path.as_os_str()), None, GPS_DEFAULT).ok()?;
            let v = store.GetValue(&PKEY_Media_Duration).ok()?;
            let hns = PropVariantToUInt64(&v).ok()?;
            (hns > 0).then(|| hns as f64 / 10_000_000.0)
        }
    }

    /// The shell's own data object for the items (CF_HDROP, shell ID lists,
    /// file contents for virtual targets), as Explorer hands out. Items from
    /// one folder come from that folder; a mix (search results) from the
    /// desktop folder with absolute ID lists, as Explorer's search view does.
    fn drag_data(hwnd: HWND, paths: &[PathBuf]) -> Result<windows::Win32::System::Com::IDataObject> {
        let ids = pidls(paths)?;
        unsafe {
            if super::same_folder(paths) {
                let folder: IShellFolder = SHBindToParent(ids.0[0], None)?;
                let children: Vec<*const ITEMIDLIST> = ids.0.iter().map(|p| ILFindLastID(*p) as *const _).collect();
                Ok(folder.GetUIObjectOf(hwnd, &children, None)?)
            } else {
                let desktop = SHGetDesktopFolder()?;
                let abs: Vec<*const ITEMIDLIST> = ids.0.iter().map(|p| *p as *const _).collect();
                Ok(desktop.GetUIObjectOf(hwnd, &abs, None)?)
            }
        }
    }

    pub fn drag_out(hwnd: isize, paths: &[PathBuf]) -> Result<u32> {
        use windows::Win32::System::Ole::{IDropSource, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
        use windows::Win32::UI::Shell::SHDoDragDrop;
        let hwnd = hwnd_of(hwnd);
        let data = drag_data(hwnd, paths)?;
        unsafe {
            // A null drop source: the shell's default one (Esc cancels, the
            // button going up drops, drag images from the data object).
            crate::crashlog::set_menu_phase(crate::crashlog::MenuPhase::Dragging);
            let effect = SHDoDragDrop(Some(hwnd), &data, None::<&IDropSource>, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK);
            // winit took the mouse capture on button-down and counts on seeing
            // the button-up to give it back; Windows' drag loop ate that. A
            // release here resets winit's count (WM_CAPTURECHANGED), so clicks
            // on other windows aren't kept by trees afterwards.
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
            Ok(effect?.0)
        }
    }

    pub fn pointer_outside_window(h: isize) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, WindowFromPoint, GA_ROOT};
        unsafe {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_err() {
                return false;
            }
            let under = WindowFromPoint(pt);
            under.is_invalid() || GetAncestor(under, GA_ROOT) != hwnd_of(h)
        }
    }

    pub fn remove_stale_sift_verbs() -> usize {
        use windows::Win32::Foundation::ERROR_SUCCESS;
        use windows::Win32::System::Registry::{RegDeleteTreeW, RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ};
        let mut removed = 0;
        for key in [r"Software\Classes\Directory\shell\sift", r"Software\Classes\Drive\shell\sift", r"Software\Classes\Directory\Background\shell\sift"] {
            let sub = HSTRING::from(format!(r"{key}\command"));
            let mut buf = [0u16; 1024];
            let mut size = (buf.len() * 2) as u32;
            let r = unsafe {
                RegGetValueW(HKEY_CURRENT_USER, &sub, PCWSTR::null(), RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut size))
            };
            if r != ERROR_SUCCESS {
                continue;
            }
            let n = (size as usize / 2).min(buf.len());
            let cmd = String::from_utf16_lossy(&buf[..n]);
            if super::is_stale_sift_command(cmd.trim_end_matches('\0')) && unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(key)) } == ERROR_SUCCESS {
                removed += 1;
            }
        }
        removed
    }

    /// The file list an app reads from a drop (CF_HDROP: what winit apps,
    /// browsers and chat apps ask for).
    #[cfg(test)]
    pub fn dragged_file_list(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
        use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
        use windows::Win32::System::Ole::{OleInitialize, ReleaseStgMedium, CF_HDROP};
        use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
        unsafe {
            let _ = OleInitialize(None);
            let data = drag_data(HWND::default(), paths)?;
            let fmt = FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
            let mut medium = data.GetData(&fmt)?;
            let drop = HDROP(medium.u.hGlobal.0);
            let n = DragQueryFileW(drop, u32::MAX, None);
            let mut out = Vec::new();
            for i in 0..n {
                let mut buf = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
                let len = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                out.push(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
            }
            ReleaseStgMedium(&mut medium);
            Ok(out)
        }
    }

    #[allow(dead_code)]
    fn _assert_interface<T: Interface>() {}
}

#[cfg(test)]
mod menu_tests {
    use super::*;

    /// Dropping on another app has to give it the same file list Explorer
    /// does, for one folder and for search results from several.
    #[cfg(windows)]
    #[test]
    fn dragged_out_files_carry_a_plain_file_list() {
        let d = std::env::temp_dir().join(format!("trees-dragout-{}", std::process::id()));
        let _ = std::fs::create_dir_all(d.join("a"));
        let _ = std::fs::create_dir_all(d.join("b"));
        let d = crate::labels::real_path(&d).unwrap_or(d);
        let files = [d.join("a").join("clip one.mp4"), d.join("a").join("Zoë.mkv"), d.join("b").join("two.mp4")];
        for f in &files {
            std::fs::write(f, b"x").unwrap();
        }
        let sorted = |mut v: Vec<PathBuf>| {
            v.sort();
            v
        };
        assert_eq!(win::dragged_file_list(&files[..1]).unwrap(), files[..1]);
        assert_eq!(sorted(win::dragged_file_list(&files[..2]).unwrap()), sorted(files[..2].to_vec()), "one folder");
        assert_eq!(sorted(win::dragged_file_list(&files).unwrap()), sorted(files.to_vec()), "several folders");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn native_menu_only_for_one_folder_and_a_sane_count() {
        let p = |s: &str| PathBuf::from(s);
        if cfg!(windows) {
            assert!(native_menu_ok(&[p(r"D:\A\clip.mp4"), p(r"d:\a\Notes.txt")]));
            assert!(!native_menu_ok(&[p(r"D:\A\clip.mp4"), p(r"E:\B\notes.txt")]));
            assert!(!native_menu_ok(&[p(r"D:\A\clip.mp4"), p(r"D:\A\sub\x.txt")]));
        } else {
            assert!(native_menu_ok(&[p("/a/clip.mp4"), p("/a/notes.txt")]));
            assert!(!native_menu_ok(&[p("/a/clip.mp4"), p("/b/notes.txt")]));
        }
        assert!(!native_menu_ok(&[]));
        let many: Vec<PathBuf> = (0..=NATIVE_MENU_MAX).map(|i| p(&format!("/a/{i}"))).collect();
        assert!(!native_menu_ok(&many));
        assert!(native_menu_ok(&many[..NATIVE_MENU_MAX]));
    }

    #[test]
    fn only_sift_commands_count_as_stale() {
        assert!(is_stale_sift_command(r#""C:\Users\g\AppData\Local\Programs\sift\sift.exe" "%V""#));
        assert!(is_stale_sift_command(r#"C:/Programs/SIFT/SIFT.EXE "%V""#));
        assert!(is_stale_sift_command(r#""sift.exe" "%V""#));
        assert!(!is_stale_sift_command(r#""C:\Users\g\AppData\Local\Programs\sift\trees.exe" "%V""#));
        assert!(!is_stale_sift_command(r#""C:\tools\mysift.exe" "%V""#));
        assert!(!is_stale_sift_command(""));
    }

    #[test]
    fn own_verbs_are_not_offered_for_pinning() {
        note_verb("rename", "Rename");
        note_verb("Trees", "Open in trees");
        note_verb("test.verb.pin", "&Pin me\tCtrl+P");
        note_verb("test.verb.pin", "again");
        note_verb("test.verb.blank", "");
        let seen = seen_verbs();
        assert!(!seen.iter().any(|(v, _)| v == "rename" || v == "Trees" || v == "test.verb.blank"));
        assert_eq!(seen.iter().filter(|(v, _)| v == "test.verb.pin").count(), 1);
        assert!(seen.iter().any(|(v, l)| v == "test.verb.pin" && l == "Pin me"));
        assert!(is_own_verb("SIFT") && is_own_verb("trees") && !is_own_verb("open"));
    }
}

#[cfg(test)]
mod drive_tests {
    use super::*;

    #[test]
    fn network_drives_arent_searched_by_default() {
        let d = |mount: &str, total, free, share: Option<&str>| Drive { mount: mount.into(), label: String::new(), total, free, removable: false, share: share.map(Into::into), same_as: None, reach: Reach::Here };
        let all = [d("C:/", 100, 25, None), d("Y:/", 0, 0, Some("x"))];
        assert_eq!(search_roots(&all), [PathBuf::from("C:/")]);
        assert_eq!((all[0].used(), all[1].used()), (Some(0.75), None), "unknown isn't full");
        assert_eq!(all[1].space_text(), "Size not known");
        assert_eq!(share_label("Y:", r"\\nas\Photos"), "Photos (Y:)");
        assert_eq!(share_label("Y:", ""), "Network drive (Y:)");
    }

    #[test]
    fn two_shares_on_one_disk_show_its_space_once() {
        let d = |l: &str, total, free, share: &str| Drive { mount: l.into(), label: l.into(), total, free, removable: false, share: Some(share.into()), same_as: None, reach: Reach::Here };
        let mut v = [d("U", 9000, 400, r"\\nas\a"), d("V", 9000, 401, r"\\NAS\b"), d("W", 9000, 5000, r"\\nas\other-disk"), d("X", 9000, 400, r"\\pc\c"), d("Y", 9000, 402, r"\\nas\d"), d("Z", 0, 0, r"\\nas\asleep")];
        mark_same_disk(&mut v);
        let same: Vec<_> = v.iter().map(|d| d.same_as.as_deref()).collect();
        assert_eq!(same, [None, Some("U"), None, None, Some("U"), None]);
        assert_eq!((v[1].used(), v[1].space_text().as_str()), (None, "Same disk as U"));
    }

    #[test]
    fn a_network_drive_that_is_off_shows_and_says_so() {
        let (hold, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let on = up.clone();
        let ask = move |r: &str| match r {
            "P:\\" => (Reach::Here, 1000, 250),
            "Q:\\" if on.load(std::sync::atomic::Ordering::SeqCst) => (Reach::Here, 500, 100),
            "Q:\\" => (Reach::Away, 0, 0),
            _ => {
                let _ = held.lock().unwrap().recv();
                (Reach::Away, 0, 0)
            }
        };
        let s = Arc::new(Sizes { ask: Box::new(ask), known: Default::default(), answer: Condvar::new(), wait: Duration::from_millis(200), patience: Duration::from_millis(900), again: Duration::from_millis(50), lost: Duration::from_secs(60), most: Duration::from_secs(60) });
        let list = || listed(["P", "Q", "R"].map(|l| (format!("{l}:"), format!(r"\\nas{l}\x"))).into(), &s);
        let say = || list().iter().map(|d| d.space_text()).collect::<Vec<_>>();
        let t = Instant::now();
        let v = list();
        assert!(t.elapsed() < Duration::from_millis(800), "the list doesn't wait for R");
        assert_eq!(v.iter().map(|d| d.label.as_str()).collect::<Vec<_>>(), ["x (P:)", "x (Q:)", "x (R:)"]);
        assert_eq!(v.iter().map(|d| d.reach).collect::<Vec<_>>(), [Reach::Here, Reach::Away, Reach::Asking]);
        assert_eq!(say(), ["250 bytes free of 1000 bytes", "Not answering right now", "Asking for its size…"]);
        // R still hasn't answered, and Q is switched on meanwhile.
        up.store(true, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(1000));
        say();
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(say()[1..], ["100 bytes free of 500 bytes", "Not answering right now"]);
        drop(hold);
    }

    /// With the times trees really uses; the clock is put forward instead of
    /// waiting.
    #[test]
    fn a_drive_that_never_answers_is_asked_again() {
        use std::sync::mpsc::{channel, Sender};
        let (tell, asked) = channel::<Sender<Answer>>();
        let tell = Mutex::new(tell);
        // Each question waits for its answer from the test.
        let s = Sizes::new(move |_| {
            let (answer, wait) = channel();
            let _ = tell.lock().unwrap().send(answer);
            wait.recv().unwrap_or((Reach::Away, 0, 0))
        });
        let soon = Duration::from_secs(10);
        let later = |secs| {
            let mut g = s.known.lock().unwrap();
            let a = g.get_mut("R").unwrap();
            for t in [&mut a.at, &mut a.since].into_iter().flatten() {
                *t = t.checked_sub(Duration::from_secs(secs)).unwrap();
            }
        };
        let reach = || s.of("R").0;
        let times_asked = || s.known.lock().unwrap()["R"].asked;
        let answered = |n| {
            let t = Instant::now();
            while s.known.lock().unwrap()["R"].answered < n {
                assert!(t.elapsed() < soon, "no answer");
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        let t = Instant::now();
        assert_eq!(reach(), Reach::Asking);
        assert!(t.elapsed() >= Duration::from_millis(200), "a quick drive has its size in the first list");
        assert!(t.elapsed() < Duration::from_secs(5), "the list doesn't wait for this one");
        let first = asked.recv_timeout(soon).unwrap();
        later(5);
        assert_eq!(reach(), Reach::Asking, "a sleeping disk needs some seconds");
        later(10);
        assert_eq!((reach(), times_asked()), (Reach::Away, 1));
        later(50);
        assert_eq!((reach(), times_asked()), (Reach::Away, 2), "asked anew, and still away meanwhile");
        let second = asked.recv_timeout(soon).unwrap();
        later(70);
        assert_eq!((reach(), times_asked()), (Reach::Away, 2), "twice as long the second time");
        later(60);
        assert_eq!((reach(), times_asked()), (Reach::Away, 3));
        let third = asked.recv_timeout(soon).unwrap();

        // The computer is back.
        third.send((Reach::Here, 500, 100)).unwrap();
        answered(3);
        assert_eq!(s.of("R"), (Reach::Here, 500, 100));
        // What the earlier ones say at last is old.
        drop(first);
        drop(second);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(s.of("R"), (Reach::Here, 500, 100));
        later(20);
        assert_eq!((reach(), times_asked()), (Reach::Here, 3), "not asked that often");
        later(20);
        assert_eq!((reach(), times_asked()), (Reach::Here, 4));
        // Away for long: never more than half an hour between two questions.
        s.known.lock().unwrap().get_mut("R").unwrap().lost = 40;
        later(29 * 60);
        assert_eq!((reach(), times_asked()), (Reach::Away, 4));
        later(2 * 60);
        assert_eq!((reach(), times_asked()), (Reach::Away, 5));
    }

    /// Every letter Windows calls a network drive is in the list. Only says
    /// something on a PC that has one.
    #[cfg(windows)]
    #[test]
    fn every_network_letter_is_listed() {
        use windows::Win32::Storage::FileSystem::GetDriveTypeW;
        let listed = drives();
        assert!(listed.iter().filter(|d| d.mount.as_os_str().len() == 3).all(|d| letters().contains(&d.mount)), "{:?}", letters());
        for c in b'A'..=b'Z' {
            let root = format!("{}:\\", c as char);
            if unsafe { GetDriveTypeW(&windows::core::HSTRING::from(&root)) } == 4 {
                assert!(listed.iter().any(|d| d.mount == Path::new(&root) && d.share.is_some()), "{root}");
            }
        }
    }
}
