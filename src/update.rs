//! trees' updater, trimmed from scrub's (`crates/scrub/src/update.rs`):
//! finds the newest release of Gabriel-is/trees on GitHub, downloads the
//! installer, checks it, and installs it when trees closes (automatically,
//! or right away with "Restart to update").
//!
//! - A release is offered only when complete: not a draft, an X.Y.Z tag,
//!   `trees-X.Y.Z-windows-x64-setup.exe` fully uploaded. Never a downgrade.
//! - HTTPS to GitHub's hosts only, every redirect hop checked; the file must
//!   be exactly the listed size and match `<installer>.sha256`, else it's
//!   thrown away. A release without a checksum is never offered.
//! - Installing (Windows): a copy of trees.exe in the temp folder (the helper)
//!   waits for trees to exit, checks the installer against its checksum once
//!   more, runs it silently, then starts the new trees if asked. A per-user install needs no admin prompt.
//! - Only installed copies (the installer's unins000.exe beside trees.exe)
//!   update themselves; the zip build just says a new version is out.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub const RELEASES_API: &str = "https://api.github.com/repos/Gabriel-is/trees/releases?per_page=20";
pub const RELEASES_PAGE: &str = "https://github.com/Gabriel-is/trees/releases";
/// First automatic check this long after the last one (across restarts)...
pub const MIN_GAP: u64 = 60 * 60;
/// ...then one every this often while trees stays open.
pub const EVERY: u64 = 6 * 60 * 60;
const HOSTS: &[&str] = &["github.com", "api.github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Version(pub u32, pub u32, pub u32);

impl Version {
    pub fn parse(s: &str) -> Option<Version> {
        let s = s.trim();
        let s = s.strip_prefix('v').unwrap_or(s);
        let mut it = s.split('.');
        let mut n = [0u32; 3];
        for slot in &mut n {
            let p = it.next()?;
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            *slot = p.parse().ok()?;
        }
        it.next().is_none().then_some(Version(n[0], n[1], n[2]))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

pub fn current() -> Version {
    std::env::var("TREES_UPDATE_PRETEND_VERSION").ok().and_then(|v| Version::parse(&v)).or_else(|| Version::parse(env!("CARGO_PKG_VERSION"))).unwrap_or_default()
}

pub fn installer_name(v: Version) -> String {
    format!("trees-{v}-windows-x64-setup.exe")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub prerelease: bool,
    pub notes: String,
    pub page: String,
    pub assets: Vec<Asset>,
}

impl Release {
    fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }

    /// The installer and its checksum. None without both (a checksum may
    /// still be uploading).
    pub fn download(&self) -> Option<(&Asset, &Asset)> {
        let main = self.asset(&installer_name(self.version))?;
        Some((main, self.asset(&format!("{}.sha256", main.name))?))
    }
}

pub fn release_entry(rel: &serde_json::Value) -> Option<Release> {
    if rel.get("draft").and_then(|d| d.as_bool()).unwrap_or(false) {
        return None;
    }
    let version = Version::parse(rel.get("tag_name")?.as_str()?)?;
    let mut assets = Vec::new();
    for a in rel.get("assets").and_then(|a| a.as_array()).into_iter().flatten() {
        let name = a.get("name").and_then(|n| n.as_str()).unwrap_or_default();
        let size = a.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
        let uploaded = a.get("state").and_then(|s| s.as_str()) == Some("uploaded");
        let url = a.get("browser_download_url").and_then(|u| u.as_str()).unwrap_or_default();
        if !name.is_empty() && uploaded && size > 0 && !url.is_empty() {
            assets.push(Asset { name: name.into(), url: url.into(), size });
        }
    }
    let r = Release {
        version,
        prerelease: rel.get("prerelease").and_then(|p| p.as_bool()).unwrap_or(false),
        notes: rel.get("body").and_then(|b| b.as_str()).unwrap_or_default().to_string(),
        page: rel.get("html_url").and_then(|u| u.as_str()).unwrap_or(RELEASES_PAGE).to_string(),
        assets,
    };
    r.download().is_some().then_some(r)
}

pub fn parse_releases(json: &str) -> Result<Vec<Release>, String> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|_| "GitHub's answer wasn't readable".to_string())?;
    Ok(v.as_array().ok_or("GitHub's answer wasn't a list")?.iter().filter_map(release_entry).collect())
}

/// The newest complete release (pre-releases too when `newest`), if it's
/// newer than `now` and not the skipped one.
pub fn pick(releases: &[Release], newest: bool, now: Version, skipped: Option<Version>) -> Option<&Release> {
    releases.iter().filter(|r| newest || !r.prerelease).max_by_key(|r| r.version).filter(|r| r.version > now && skipped != Some(r.version))
}

pub fn parse_sha256(text: &str, file_name: &str) -> Option<String> {
    let mut only = None;
    let mut lines = 0;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        lines += 1;
        let mut parts = line.split_whitespace();
        let hex = parts.next()?;
        let name = parts.next().map(|n| n.trim_start_matches('*'));
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let hex = hex.to_ascii_lowercase();
        match name {
            Some(n) if n == file_name => return Some(hex),
            Some(_) => {}
            None => only = Some(hex),
        }
    }
    only.filter(|_| lines == 1)
}

pub fn allowed_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !host.contains('@') && !host.contains(':') && HOSTS.iter().any(|h| host.eq_ignore_ascii_case(h))
}

fn get(url: &str) -> Result<ureq::Response, String> {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .user_agent(concat!("trees-updater/", env!("CARGO_PKG_VERSION")))
        .build();
    let mut url = url.to_string();
    for _ in 0..6 {
        if !allowed_url(&url) {
            return Err("the download went somewhere other than GitHub; stopped".into());
        }
        let resp = match agent.get(&url).set("Accept", "application/vnd.github+json, application/octet-stream;q=0.9, */*;q=0.8").call() {
            Ok(r) => r,
            Err(ureq::Error::Status(403 | 429, _)) => return Err("GitHub is limiting checks right now; try again in an hour".into()),
            Err(ureq::Error::Status(code, _)) => return Err(format!("GitHub answered {code}")),
            Err(e) => return Err(format!("couldn't reach GitHub ({})", e.kind())),
        };
        if (300..400).contains(&resp.status()) {
            url = resp.header("location").ok_or("GitHub sent a redirect without a target")?.to_string();
            continue;
        }
        return Ok(resp);
    }
    Err("too many redirects".into())
}

pub fn work_dir() -> PathBuf {
    std::env::temp_dir().join("trees-update")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// Opens `file` and checks its SHA-256 is `want`. The handle that comes back
/// is the checked file: on Windows nobody can change, replace or delete it
/// until the handle is dropped, so hold it while starting the installer.
pub fn open_verified(file: &Path, want: &str) -> Result<std::fs::File, String> {
    use sha2::Digest;
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        o.share_mode(FILE_SHARE_READ);
    }
    let mut f = o.open(file).map_err(|e| format!("The downloaded installer couldn't be opened ({}).", e.kind()))?;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => h.update(&buf[..n]),
            Err(e) => return Err(format!("The downloaded installer couldn't be read ({}).", e.kind())),
        }
    }
    if want.len() != 64 || !hex(&h.finalize()).eq_ignore_ascii_case(want) {
        return Err("The downloaded installer changed after it was checked, so it wasn't run.".into());
    }
    Ok(f)
}

/// Copy `reader` to `dest`: exactly `size` bytes with SHA-256 `want`, or
/// nothing is left behind.
pub fn save_checked(mut reader: impl Read, dest: &Path, size: u64, want: &str, progress: &dyn Fn(u64)) -> Result<(), String> {
    use sha2::Digest;
    use std::io::Write;
    let part = dest.with_extension("part");
    let result = (|| {
        let mut f = std::fs::File::create(&part).map_err(|e| format!("couldn't save the download ({})", e.kind()))?;
        let mut h = sha2::Sha256::new();
        let mut done = 0u64;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = reader.read(&mut buf).map_err(|e| format!("the download broke off ({})", e.kind()))?;
            if n == 0 {
                break;
            }
            done += n as u64;
            if done > size {
                return Err("the download was bigger than GitHub said; thrown away".to_string());
            }
            h.update(&buf[..n]);
            f.write_all(&buf[..n]).map_err(|e| format!("couldn't save the download ({})", e.kind()))?;
            progress(done);
        }
        if done != size {
            return Err("the download stopped early; thrown away".to_string());
        }
        if !hex(&h.finalize()).eq_ignore_ascii_case(want) {
            return Err("the download didn't match its checksum; thrown away".to_string());
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            let _ = std::fs::remove_file(dest);
            std::fs::rename(&part, dest).map_err(|e| format!("couldn't save the download ({})", e.kind()))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

// ------------------------------------------------------------- state

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub last_check: u64,
    pub skipped: String,
}

fn saved_path() -> PathBuf {
    crate::settings::config_dir().join("update.json")
}

pub fn load_saved() -> Saved {
    std::fs::read(saved_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn store_saved(f: impl FnOnce(&mut Saved)) {
    let mut s = load_saved();
    f(&mut s);
    let _ = std::fs::create_dir_all(crate::settings::config_dir());
    if let Ok(b) = serde_json::to_vec_pretty(&s) {
        let _ = std::fs::write(saved_path(), b);
    }
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[derive(Clone, Debug, PartialEq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Checking,
    UpToDate,
    /// Newer release found (not downloaded: zip copy, or auto updates off).
    Available,
    Downloading(u64, u64),
    /// Downloaded and checked; installs when trees closes.
    Ready,
    Failed(String),
}

#[derive(Clone, Debug, Default)]
pub struct State {
    pub phase: Phase,
    pub release: Option<Release>,
    pub file: Option<PathBuf>,
    /// The release's SHA-256 for `file`, checked again before it's run.
    pub sha256: String,
    /// Set on a check started from the menu (say "up to date" out loud).
    pub manual: bool,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static INSTALL_ON_EXIT: Mutex<Option<bool>> = Mutex::new(None);

pub fn state() -> State {
    STATE.lock().unwrap().clone().unwrap_or_default()
}

fn update_state(f: impl FnOnce(&mut State)) {
    let mut g = STATE.lock().unwrap();
    f(g.get_or_insert_with(State::default));
}

static LOOKING: AtomicBool = AtomicBool::new(false);

/// Ends the look however it ends: done, crashed, or never started.
struct Looked;

impl Drop for Looked {
    fn drop(&mut self) {
        LOOKING.store(false, Ordering::SeqCst);
    }
}

/// Starts the automatic check when it's time. When the last one was is read
/// from a file, so on a thread: the window asks every minute.
pub fn check_if_due(newest: bool, download: bool, ctx: eframe::egui::Context) {
    static CHECKED: AtomicBool = AtomicBool::new(false);
    // A slow disk may still be at the last one.
    if LOOKING.swap(true, Ordering::SeqCst) {
        return;
    }
    let looked = Looked;
    let look = move || {
        let _looked = looked;
        #[cfg(test)]
        assert!(!*tests::CRASH.lock().unwrap(), "a test's crash");
        if check_due(unix_now(), load_saved().last_check, CHECKED.load(Ordering::SeqCst)) {
            CHECKED.store(true, Ordering::SeqCst);
            start_check(newest, download, false, ctx);
        }
    };
    crate::saver::start("trees-update-due", look); // not started: again in a minute
}

/// Check now (and download when `download` and this copy can install).
pub fn start_check(newest: bool, download: bool, manual: bool, ctx: eframe::egui::Context) {
    // Looked at and taken in one go: two threads may ask at once.
    let mut taken = false;
    update_state(|s| {
        if !matches!(s.phase, Phase::Checking | Phase::Downloading(..) | Phase::Ready) {
            s.phase = Phase::Checking;
            s.manual = manual;
            taken = true;
        }
    });
    if !taken {
        return;
    }
    let c = ctx.clone();
    checking(c, move || {
        let r = (|| -> Result<Option<Release>, String> {
            let body = get(RELEASES_API)?.into_string().map_err(|e| format!("couldn't read GitHub's answer ({})", e.kind()))?;
            let list = parse_releases(&body)?;
            let skipped = Version::parse(&load_saved().skipped);
            Ok(pick(&list, newest, current(), if manual { None } else { skipped }).cloned())
        })();
        store_saved(|s| s.last_check = unix_now());
        match r {
            Ok(None) => update_state(|s| s.phase = Phase::UpToDate),
            Err(e) => update_state(|s| s.phase = Phase::Failed(e)),
            Ok(Some(rel)) => {
                update_state(|s| {
                    s.release = Some(rel.clone());
                    s.phase = Phase::Available;
                });
                if download && can_install() {
                    let c = ctx.clone();
                    match fetch(&rel, &move |d, t| {
                        update_state(|s| s.phase = Phase::Downloading(d, t));
                        c.request_repaint_after(Duration::from_millis(200));
                    }) {
                        Ok((f, sha256)) => update_state(|s| {
                            s.file = Some(f);
                            s.sha256 = sha256;
                            s.phase = Phase::Ready;
                        }),
                        Err(e) => update_state(|s| s.phase = Phase::Failed(e)),
                    }
                }
            }
        }
        ctx.request_repaint();
    });
}

/// Does the check on a thread. However that ends, it isn't still checking:
/// no other check would ever start.
fn checking(ctx: eframe::egui::Context, work: impl FnOnce() + Send + 'static) {
    let failed = |why: &str| update_state(|s| s.phase = Phase::Failed(why.into()));
    let run = move || {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).is_err() {
            failed("trees had a problem");
            ctx.request_repaint();
        }
    };
    if !crate::saver::start("trees-update", run) {
        failed("the computer is too busy right now");
    }
}

/// The installer, saved and checked, and its SHA-256.
fn fetch(r: &Release, progress: &dyn Fn(u64, u64)) -> Result<(PathBuf, String), String> {
    let (asset, sum) = r.download().ok_or("this release has no Windows installer with a checksum")?;
    if asset.name.contains(['/', '\\']) || asset.name.contains("..") {
        return Err("odd file name on the release".into());
    }
    let mut t = String::new();
    get(&sum.url)?.into_reader().take(64 * 1024).read_to_string(&mut t).map_err(|e| format!("couldn't read the checksum ({})", e.kind()))?;
    let want = parse_sha256(&t, &asset.name).ok_or("the release's checksum file wasn't readable")?;
    let dir = work_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("couldn't make the download folder ({})", e.kind()))?;
    let dest = dir.join(&asset.name);
    let total = asset.size;
    save_checked(get(&asset.url)?.into_reader(), &dest, total, &want, &|d| progress(d, total))?;
    Ok((dest, want))
}

pub fn skip_current() {
    if let Some(r) = state().release {
        store_saved(|s| s.skipped = r.version.to_string());
        update_state(|s| s.phase = Phase::Idle);
    }
}

/// Is an automatic check due? (`checked` = one already ran this session.)
pub fn check_due(now: u64, last: u64, checked: bool) -> bool {
    let gap = if checked { EVERY } else { MIN_GAP };
    now.saturating_sub(last) >= gap
}

// ------------------------------------------------------------- installing

/// This copy was put there by the installer (so it can replace itself).
pub fn can_install() -> bool {
    cfg!(windows) && std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("unins000.exe").is_file())).unwrap_or(false)
}

fn under_program_files(dir: &Path) -> bool {
    let d = dir.to_string_lossy().to_ascii_lowercase();
    ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"].iter().filter_map(std::env::var_os).any(|pf| {
        let pf = pf.to_string_lossy().to_ascii_lowercase();
        let pf = pf.trim_end_matches('\\');
        !pf.is_empty() && (d == pf || d.starts_with(&format!("{pf}\\")))
    })
}

/// "Restart to update" was called off: back to the usual way.
pub fn dont_restart() {
    *INSTALL_ON_EXIT.lock().unwrap() = None;
}

/// Install the ready update when trees closes; `relaunch` starts the new trees.
pub fn install_on_exit(relaunch: bool) {
    *INSTALL_ON_EXIT.lock().unwrap() = Some(relaunch);
}

/// From App::on_exit: run an asked-for install, or (automatic updates) the
/// ready one without restarting.
pub fn on_exit(auto: bool) {
    let asked = INSTALL_ON_EXIT.lock().unwrap().take();
    let st = state();
    let relaunch = match asked {
        Some(r) => r,
        None if auto && st.phase == Phase::Ready => false,
        None => return,
    };
    let (Some(r), Some(file)) = (st.release, st.file) else { return };
    if r.version <= current() {
        return;
    }
    #[cfg(windows)]
    let _ = win::launch_helper(&file, &st.sha256, r.version, relaunch);
    #[cfg(not(windows))]
    let _ = (file, relaunch, st.sha256);
}

pub const HELPER_FLAG: &str = "--apply-update";

/// `trees --apply-update <installer> <pid> <all|user> <version> <sha256> [<relaunch exe>]`.
/// True when this process was the helper (main then exits).
pub fn helper_main() -> bool {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some(HELPER_FLAG) {
        return false;
    }
    #[cfg(windows)]
    win::helper(&args[2..]);
    true
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Outcome {
    pub version: String,
    pub ok: bool,
    pub message: String,
}

fn outcome_path() -> PathBuf {
    crate::settings::config_dir().join("update-result.json")
}

/// What the last install did, once (read and cleared at startup).
pub fn take_outcome() -> Option<Outcome> {
    let p = outcome_path();
    let o = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice(&b).ok());
    if o.is_some() {
        let _ = std::fs::remove_file(&p);
    }
    o
}

pub fn installer_switches(all_users: bool) -> Vec<&'static str> {
    vec!["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS", if all_users { "/ALLUSERS" } else { "/CURRENTUSER" }]
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::process::CommandExt;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    pub fn launch_helper(installer: &Path, sha256: &str, v: Version, relaunch: bool) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let all = exe.parent().is_some_and(under_program_files);
        let dir = work_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let helper = dir.join("trees-update-helper.exe");
        std::fs::copy(&exe, &helper).map_err(|e| e.to_string())?;
        let mut args = vec![HELPER_FLAG.to_string(), installer.to_string_lossy().into(), std::process::id().to_string(), if all { "all" } else { "user" }.into(), v.to_string(), sha256.to_string()];
        if relaunch {
            args.push(exe.to_string_lossy().into());
        }
        std::process::Command::new(&helper)
            .args(args)
            .current_dir(&dir)
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn wait_for_exit(pid: u32) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
                let _ = WaitForSingleObject(h, 60_000);
                let _ = CloseHandle(h);
            }
        }
    }

    pub fn helper(a: &[String]) {
        let (Some(installer), Some(pid), Some(scope), Some(version), Some(sha256)) = (a.first(), a.get(1).and_then(|p| p.parse().ok()), a.get(2), a.get(3), a.get(4)) else { return };
        wait_for_exit(pid);
        std::thread::sleep(Duration::from_millis(500));
        // `_held` keeps the file as checked for as long as the installer runs.
        let (ok, message) = match open_verified(Path::new(installer), sha256) {
            Err(e) => (false, e),
            Ok(_held) => match std::process::Command::new(installer).args(installer_switches(scope == "all")).current_dir(work_dir()).status() {
                Ok(s) if s.success() => (true, String::new()),
                Ok(s) if matches!(s.code(), Some(2) | Some(5)) => (false, "The update was cancelled (Windows' permission prompt declined?).".into()),
                Ok(s) => (false, format!("The installer stopped with code {}.", s.code().unwrap_or(-1))),
                Err(e) => (false, format!("The installer didn't start ({}).", e.kind())),
            },
        };
        let _ = std::fs::create_dir_all(crate::settings::config_dir());
        if let Ok(b) = serde_json::to_vec(&Outcome { version: version.clone(), ok, message }) {
            let _ = std::fs::write(outcome_path(), b);
        }
        if let Some(exe) = a.get(5) {
            let mut cmd = std::process::Command::new(exe);
            if let Some(d) = Path::new(exe).parent() {
                cmd.current_dir(d);
            }
            let _ = cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP).spawn();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rel(tag: &str, pre: bool, files: &[(&str, &str)]) -> serde_json::Value {
        json!({"tag_name": tag, "prerelease": pre, "draft": false, "html_url": "https://github.com/Gabriel-is/trees/releases/x",
            "assets": files.iter().map(|(n, st)| json!({"name": n, "size": 10, "state": st, "browser_download_url": format!("https://github.com/d/{n}")})).collect::<Vec<_>>()})
    }

    #[test]
    fn versions_and_picking() {
        assert_eq!(Version::parse("v0.2.10"), Some(Version(0, 2, 10)));
        assert_eq!(Version::parse("0.2"), None);
        assert_eq!(Version::parse("0.2.0-beta"), None);
        let list = json!([
            rel("v0.3.0", true, &[("trees-0.3.0-windows-x64-setup.exe", "uploaded"), ("trees-0.3.0-windows-x64-setup.exe.sha256", "uploaded")]),
            rel("v0.6.0", false, &[("trees-0.6.0-windows-x64-setup.exe", "uploaded")]),
            rel("v0.2.5", false, &[("trees-0.2.5-windows-x64-setup.exe", "uploaded"), ("trees-0.2.5-windows-x64-setup.exe.sha256", "uploaded")]),
            rel("v0.4.0", false, &[("trees-0.4.0-windows-x64-setup.exe", "uploaded"), ("trees-0.4.0-windows-x64-setup.exe.sha256", "new")]),
            rel("v0.5.0", false, &[("trees-0.5.0-windows-x64.zip", "uploaded")]),
        ]);
        let l = parse_releases(&list.to_string()).unwrap();
        // 0.4.0 is still uploading its checksum, 0.5.0 has no installer,
        // 0.6.0 has no checksum at all.
        assert_eq!(l.iter().map(|r| r.version).collect::<Vec<_>>(), [Version(0, 3, 0), Version(0, 2, 5)]);
        let now = Version(0, 2, 0);
        assert_eq!(pick(&l, true, now, None).unwrap().version, Version(0, 3, 0));
        assert_eq!(pick(&l, false, now, None).unwrap().version, Version(0, 2, 5));
        assert!(pick(&l, true, Version(0, 3, 0), None).is_none(), "never the same or older");
        assert!(pick(&l, true, now, Some(Version(0, 3, 0))).is_none(), "skipped");
    }

    #[test]
    fn checksums_and_urls() {
        let h = "a".repeat(64);
        assert_eq!(parse_sha256(&format!("{h}  trees.exe\n{}  other\n", "b".repeat(64)), "trees.exe"), Some(h.clone()));
        assert_eq!(parse_sha256(&h.to_uppercase(), "x"), Some(h.clone()));
        assert!(allowed_url("https://objects.githubusercontent.com/x"));
        assert!(!allowed_url("http://github.com/x"));
        assert!(!allowed_url("https://github.com@evil.com/x"));
        assert!(!allowed_url("https://evil.com/github.com"));
    }

    #[test]
    fn save_checked_insists_on_size_and_hash() {
        let d = std::env::temp_dir().join(format!("trees-upd-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("x.exe");
        let sum = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"; // "hello"
        assert!(save_checked(&b"hello"[..], &f, 5, sum, &|_| {}).is_ok());
        assert!(f.is_file());
        assert!(save_checked(&b"hellO"[..], &f, 5, sum, &|_| {}).is_err());
        assert!(save_checked(&b"hello"[..], &d.join("y.exe"), 5, "", &|_| {}).is_err(), "no checksum, no file");
        assert!(save_checked(&b"hell"[..], &d.join("y.exe"), 5, sum, &|_| {}).is_err());
        assert!(!d.join("y.exe").exists() && !d.join("y.part").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_installer_is_checked_again_and_held() {
        let d = std::env::temp_dir().join(format!("trees-upd-verify-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("setup.exe");
        std::fs::write(&f, b"hello").unwrap();
        let sum = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let held = open_verified(&f, sum).unwrap();
        #[cfg(windows)]
        {
            assert!(std::fs::write(&f, b"other").is_err(), "can't be changed while held");
            assert!(std::fs::remove_file(&f).is_err() && std::fs::rename(&f, d.join("b.exe")).is_err());
            assert_eq!(std::fs::read(&f).unwrap(), b"hello", "but can be read (and run)");
        }
        drop(held);
        assert!(open_verified(&f, "").is_err());
        std::fs::write(&f, b"hellO").unwrap();
        assert!(open_verified(&f, sum).is_err(), "changed since the download");
        assert!(open_verified(&d.join("gone.exe"), sum).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A look waits for this, and crashes if it says so.
    pub static CRASH: std::sync::Mutex<bool> = std::sync::Mutex::new(false);

    #[test]
    fn a_check_that_cannot_run_doesnt_block_the_next() {
        let ctx = eframe::egui::Context::default;
        crate::saver::tests::NO_THREADS.set(true);
        check_if_due(false, false, ctx());
        assert!(!LOOKING.load(Ordering::SeqCst), "never looked at again");
        crate::saver::tests::NO_THREADS.set(false);
        let mut crash = CRASH.lock().unwrap();
        *crash = true;
        check_if_due(false, false, ctx());
        assert!(LOOKING.load(Ordering::SeqCst), "one look at a time");
        drop(crash);
        let t = std::time::Instant::now();
        while LOOKING.load(Ordering::SeqCst) {
            assert!(t.elapsed() < Duration::from_secs(10), "never looked at again after a crash");
            std::thread::sleep(Duration::from_millis(5));
        }
        crate::saver::tests::NO_THREADS.set(true);
        for manual in [false, true] {
            start_check(false, false, manual, ctx());
            let s = state();
            assert!(matches!(s.phase, Phase::Failed(_)) && s.manual == manual, "{:?}", s.phase);
        }
        crate::saver::tests::NO_THREADS.set(false);
        update_state(|s| s.phase = Phase::Checking);
        checking(ctx(), || panic!("for the test"));
        let t = std::time::Instant::now();
        while state().phase == Phase::Checking {
            assert!(t.elapsed() < Duration::from_secs(10), "checking forever");
            std::thread::sleep(Duration::from_millis(5));
        }
        update_state(|s| *s = State::default());
    }

    #[test]
    fn automatic_check_spacing() {
        assert!(check_due(10_000, 0, false));
        assert!(!check_due(1000, 500, false));
        assert!(!check_due(MIN_GAP * 3, MIN_GAP * 2, true));
    }
}
