//! Agent access: an AI agent (or a script) can use trees through the same
//! list of commands, over a local API, MCP or the command line. The rules are
//! in the agent-surface crate; what trees offers and what it asks about is
//! here. Off until it's turned on under Tools.

use std::path::Component;
use std::time::Duration;

use agent_surface::http::{Clients, Server};
use agent_surface::layout::{self, Layout, Panel};
use agent_surface::{Call, Command, Host, Kind as Arg, Level, Ran, Refusal, Surface, Verdict};
use serde_json::{json, Value};

use super::*;
use crate::saver::{Followed, News};
use crate::entries::SortKey;
use crate::links::{any_lead_away, elsewhere, lead_away};

/// "Allow" can't be clicked before the question has been up this long: a
/// click meant for something else mustn't land on it.
const READ_FIRST: f64 = 0.8;

/// After a no, that client can't ask anything new for this long, so the
/// person can get to the Agent access window.
const AFTER_NO: f64 = 30.0;

pub struct AgentUi {
    pub surface: Arc<Surface>,
    server: Option<Server>,
    clients: Option<Clients>,
    pub open: bool,
    name: String,
    problem: Option<String>,
    /// The question on screen, and since when.
    shown: Option<(u64, f64)>,
    /// Copies, moves and deletes an agent is waiting for.
    jobs: Vec<AgentJob>,
    /// Questions about files, and the other ones (only that they were asked).
    seen: Seen,
    asked: Seen,
    /// The person said no to this client: no new questions until then.
    no_until: std::collections::HashMap<String, f64>,
    /// Where the active tab was last frame, to tell when it moved.
    was_at: Option<Location>,
    pub panels: Vec<Panel>,
    pub layout: Followed<Layout>,
    /// Layouts from before an agent's changes.
    before: Vec<Layout>,
    save_at: Option<f64>,
    /// Sizes were set from outside: the panels must take them this frame.
    pub resized: bool,
}

struct AgentJob {
    call: u64,
    client: String,
    job: Arc<Progress>,
    /// Which "Replace or skip?" is up, and since when.
    asking: Option<((PathBuf, PathBuf), f64)>,
}

pub fn folder() -> PathBuf {
    crate::settings::config_dir().join("agent")
}

fn panels() -> Vec<Panel> {
    vec![
        Panel::new("toolbar", "Back, forward, the address and search.", &["top", "bottom"]).always_shown(),
        Panel::new("places", "Pinned folders, tags and drives.", &["left", "right"]).always_shown().sized(150.0, 210.0, 360.0),
        Panel::new("files", "The files of the open folder.", &["center"]).always_shown(),
        Panel::new("preview", "The selected file, or what's in the folder.", &["right", "left"]).sized(240.0, 340.0, 640.0),
        Panel::new("status", "Counts, sizes and running jobs.", &["bottom", "top"]).always_shown(),
    ]
}

/// A place in a picture, from edge to edge.
fn part() -> Arg {
    Arg::Number { min: 0.0, max: 1.0 }
}

fn commands(panels: &[Panel]) -> Vec<Command> {
    let path = || Arg::Text { max: 4096 };
    let paths = || Arg::Texts { items: 200, max: 4096 };
    let mut c = vec![
        Command::new("list", Level::Read, "The files in the active tab, as shown: a folder or search results.").opt("from", Arg::Int { min: 0, max: 100_000_000 }, "Skip this many first.").opt("limit", Arg::Int { min: 1, max: 1000 }, "How many; 200 if left out."),
        Command::new("go_to", Level::Change, "Open a folder in the active tab.").arg("folder", path(), "Its full path, or \"This PC\".").no_undo("use go with back"),
        Command::new("go", Level::Change, "Move the active tab back, forward or up a folder.").arg("where", Arg::choice(&["back", "forward", "up"]), "Which way.").no_undo("go the other way"),
        Command::new("open_tab", Level::Change, "Open a folder in a new tab, and show it.").arg("folder", path(), "Its full path.").no_undo("use close_tab"),
        Command::new("close_tab", Level::Change, "Close a tab. The last one stays.").arg("tab", Arg::Int { min: 0, max: 10_000 }, "Its number in state, from 0.").no_undo("open the folder again"),
        Command::new("switch_tab", Level::Change, "Show another tab.").arg("tab", Arg::Int { min: 0, max: 10_000 }, "Its number in state, from 0.").no_undo("switch back"),
        Command::new("select", Level::Change, "Select files in the active tab, instead of what's selected now.").arg("paths", paths(), "Full paths; an empty list selects nothing.").no_undo("select something else"),
        Command::new("search", Level::Change, "Search from the active tab's folder; read the results with list.").arg("text", Arg::Text { max: 500 }, "As typed in the search box, for example: beach type:video").opt("everywhere", Arg::Bool, "Search every drive.").no_undo("use go_to"),
        Command::new("set_view", Level::Change, "Change how files are shown.")
            .opt("view", Arg::choice(&["grid", "details"]), "Thumbnails or a list with columns.")
            .opt("tile", Arg::Number { min: 80.0, max: 400.0 }, "Thumbnail width.")
            .opt("sort", Arg::choice(&["name", "modified", "type", "size", "created"]), "What to sort by.")
            .opt("descending", Arg::Bool, "Largest, newest or Z first.")
            .opt("show_hidden", Arg::Bool, "Show hidden files.")
            .opt("show_extensions", Arg::Bool, "Show file extensions.")
            .no_undo("set it back"),
        Command::new("new_folder", Level::Change, "Make a new folder.").arg("folder", path(), "Its full path; the folder it goes in must exist.").undoable(),
        Command::new("rename", Level::Change, "Rename a file or folder.").arg("path", path(), "Full path.").arg("name", Arg::Text { max: 255 }, "The new name, without a folder.").undoable(),
        Command::new("copy_to", Level::Change, "Copy files into a folder. The user decides when a name is taken.").arg("paths", paths(), "Full paths.").arg("folder", path(), "Where to.").undoable(),
        Command::new("move_to", Level::Change, "Move files into a folder. The user decides when a name is taken.").arg("paths", paths(), "Full paths.").arg("folder", path(), "Where to.").undoable(),
        Command::new("tag", Level::Change, "Put a tag on files, or take it off.").arg("paths", paths(), "Full paths.").arg("tag", Arg::Text { max: 100 }, "The name of a tag there is; see state.").arg("on", Arg::Bool, "On or off.").no_undo("call it again with on the other way"),
        Command::new("open_shelf", Level::Change, "Show a shelf in the active tab: several folders, and files put there, in one view.").arg("shelf", Arg::Text { max: 100 }, "Its name; see state.").no_undo("use go with back"),
        Command::new("put_on_shelf", Level::Change, "Put folders (their contents show) or files on a shelf. Nothing moves on disk.").arg("paths", paths(), "Full paths.").arg("shelf", Arg::Text { max: 100 }, "Its name. A new shelf is made if there is none.").no_undo("use take_off_shelf"),
        Command::new("take_off_shelf", Level::Change, "Take folders or files off a shelf. They stay where they are on disk.").arg("paths", paths(), "Full paths.").arg("shelf", Arg::Text { max: 100 }, "Its name; see state.").no_undo("use put_on_shelf"),
        Command::new("picture_open", Level::Change, "Show a picture, with its editor. Read state until it's open.").arg("path", path(), "Full path of a JPG, PNG, GIF, WebP or BMP.").no_undo("use picture_close"),
        Command::new("picture_change", Level::Change, "Change the open picture. Nothing is saved until picture_save_copy.").arg("change", Arg::choice(&["turn_left", "turn_right", "flip_across", "flip_down", "auto_color", "reset_color", "reset", "undo", "redo"]), "flip_across swaps left and right, flip_down top and bottom; auto_color sets light and contrast from the picture itself; reset takes every change back.").no_undo("use the change undo"),
        Command::new("picture_crop", Level::Change, "Crop the open picture to a part of the whole.").arg("left", part(), "0 is the left edge, 1 the right.").arg("top", part(), "0 is the top, 1 the bottom.").arg("right", part(), "More than left.").arg("bottom", part(), "More than top.").no_undo("use picture_change with undo"),
        Command::new("picture_straighten", Level::Change, "Turn the open picture a little.").arg("degrees", Arg::Number { min: -45.0, max: 45.0 }, "To the right; 0 is as it was.").no_undo("use picture_change with undo"),
        crate::tone::SLIDERS.iter().fold(
            Command::new("picture_color", Level::Change, "Set light and color of the open picture. 0 does nothing; what isn't given stays as it is."),
            |c, s| c.opt(s.id(), Arg::Number { min: s.least() as f64, max: 100.0 }, s.label()),
        ).no_undo("use picture_change with undo"),
        Command::new("picture_resize", Level::Change, "Choose the size the picture is saved with.").arg("width", Arg::Int { min: 1, max: crate::picture::MAX_SIDE as i64 }, "Pixels.").arg("height", Arg::Int { min: 1, max: crate::picture::MAX_SIDE as i64 }, "Pixels.").no_undo("use picture_change with undo"),
        Command::new("picture_draw", Level::Change, "Draw on the open picture, as a new layer. The corners are parts of the picture as it shows now: 0 is left or top, 1 right or bottom.")
            .arg("shape", Arg::choice(&["line", "arrow", "box", "oval", "text", "black_out"]), "line and arrow go from left, top to right, bottom. black_out wipes what's under it in the saved picture.")
            .arg("left", part(), "0 to 1.").arg("top", part(), "0 to 1.").arg("right", part(), "0 to 1.").arg("bottom", part(), "0 to 1.")
            .opt("text", Arg::Text { max: 2000 }, "For text: what it says. It's as high as the box, in its middle.")
            .opt("color", Arg::Text { max: 7 }, "Like #e62828, which is the usual.")
            .opt("thickness", Arg::Number { min: 1.0, max: 100.0 }, "Of lines, in thousandths of the longest side. Usually 6.")
            .opt("filled", Arg::Bool, "For box and oval.")
            .opt("opacity", Arg::Number { min: 0.0, max: 100.0 }, "Usually 100.")
            .opt("blend", Arg::choice(&["normal", "multiply", "screen", "overlay"]), "Usually normal.")
            .no_undo("use picture_change with undo"),
        Command::new("picture_add", Level::Change, "Put another picture on the open one, as a new layer in the middle. Read state until it's there.").arg("path", path(), "Full path of the picture to add.").no_undo("use picture_change with undo"),
        Command::new("picture_layer", Level::Change, "Change one layer of the open picture; see state for their ids.").arg("id", Arg::Int { min: 1, max: i64::MAX }, "Which.").arg("change", Arg::choice(&["show", "hide", "up", "down", "remove"]), "up and down change what lies on what.").no_undo("use picture_change with undo"),
        Command::new("picture_save_copy", Level::Change, "Save the picture as a new file beside the original, which stays as it is. Read state for what came of it.").arg("path", path(), "Full path of the open picture.").arg("kind", Arg::choice(&["jpg", "png", "webp", "bmp"]), "The kind of file.").no_undo("recycle the copy"),
        Command::new("picture_close", Level::Change, "Close the picture. Refused while it has changes that aren't saved.").no_undo("use picture_open"),
        Command::new("undo", Level::Change, "Take back the last file change (the user is asked), or the last layout change.").arg("what", Arg::choice(&["files", "layout"]), "Which.").no_undo("do the change again"),
        Command::new("open", Level::Change, "Open a file with its usual program. The user is asked.").arg("path", path(), "Full path.").no_undo("close the program"),
        Command::new("recycle", Level::Destructive, "Move files to the Recycle Bin.").arg("paths", paths(), "Full paths.").dry_run().undoable(),
        Command::new("delete_forever", Level::Destructive, "Delete files for good, without the Recycle Bin.").arg("paths", paths(), "Full paths.").dry_run().no_undo("they're gone"),
        Command::new("sharing", Level::UserOnly, "Sharing files on the home network, its links and keys.").no_undo("it's the user's own"),
        Command::new("pairing", Level::UserOnly, "Pairing with another computer.").no_undo("it's the user's own"),
        Command::new("agent_access", Level::UserOnly, "Which agents may use trees, and for what.").no_undo("it's the user's own"),
        Command::new("install_update", Level::UserOnly, "Installing a new version of trees.").no_undo("it's the user's own"),
    ];
    c.extend(layout::commands(panels));
    c
}

impl AgentUi {
    pub fn new(ctx: &egui::Context, settings: &Settings) -> AgentUi {
        let panels = panels();
        // The file is about where panels are; until there is one, sizes and
        // the preview pane are as the settings have them.
        let mut start = Layout::new(&panels);
        let _ = start.resize(&panels, "places", settings.sidebar_width);
        let _ = start.resize(&panels, "preview", settings.pane_width);
        let _ = start.set_hidden(&panels, "preview", !settings.preview_pane);
        let c = ctx.clone();
        let layout = Followed::open(&crate::settings::config_dir().join("layout.toml"), start, std::time::Duration::from_millis(500), move || c.request_repaint());
        let c = ctx.clone();
        let surface = Surface::builder("trees", env!("CARGO_PKG_VERSION"), "trees is a file explorer on the user's own computer. The user sees everything you do in its window.")
            .commands(commands(&panels))
            .event("folder_opened", "the active tab shows another folder")
            .event("job_finished", "a copy, move or delete ended")
            .log_file(folder().join("changes.jsonl"))
            .wake(move || c.request_repaint())
            .build();
        AgentUi { surface, server: None, clients: None, open: false, name: String::new(), problem: None, shown: None, jobs: Vec::new(), seen: Seen::new(), asked: Seen::new(), no_until: Default::default(), was_at: None, panels, layout, before: Vec::new(), save_at: None, resized: false }
    }

    pub fn asking(&self) -> bool {
        self.server.is_some() && !self.surface.asks().is_empty()
    }
}

const NOT_A_PATH: Refusal = Refusal::new("bad_path", "Give a full path, without \"..\".");
const GONE: Refusal = Refusal::new("not_found", "There is nothing at that path.");
const UNSAVED: Refusal = Refusal::new("unsaved_changes", "The open picture has changes that aren't saved. Only the user can save or drop them.");
/// A number box that was left open would put its old value back.
fn forget_typed(ctx: &egui::Context) {
    if let Some(id) = ctx.memory(|m| m.focused()) {
        ctx.data_mut(|d| d.remove::<String>(id));
    }
}

const NO_PICTURE: Refusal = Refusal::new("no_picture", "No picture is open yet; see state.");
const NO_SHELF: Refusal = Refusal::new("no_such_shelf", "There is no shelf with that name; see state.");
const NO_TAB: Refusal = Refusal::new("no_such_tab", "There is no tab with that number; see state.");
const QUESTION_OPEN: Refusal = Refusal::new("question_open", "The user is answering a question about files. Try again after that.");
const FAILED: Refusal = Refusal::new("failed", "That didn't work. The user can see why in the app.");

/// A full path in its plain form. Device paths, `..` and named streams have
/// no business here.
fn plain(p: &str) -> Option<PathBuf> {
    let path = PathBuf::from(p);
    let odd = p.starts_with(r"\\?\") || p.starts_with(r"\\.\") || p.starts_with("//") || p.contains('\0') || p.split(['/', '\\']).any(|c| c == "..");
    let colon = cfg!(windows) && p.char_indices().any(|(i, c)| c == ':' && i != 1);
    (path.is_absolute() && !odd && !colon).then_some(path)
}

/// Folders where a new or changed file can make programs run or behave
/// differently: Windows, programs, app data (it has the Startup folder), dot
/// folders like .ssh, PowerShell's profiles, trees' own settings. Short names
/// (PROGRA~1) can hide any of them.
fn touchy(p: &Path) -> bool {
    const NAMES: &[&str] = &["windows", "program files", "program files (x86)", "programdata", "appdata", "startup", "powershell", "windowspowershell", "$recycle.bin", "system volume information"];
    const UNIX: &[&str] = &["etc", "bin", "sbin", "usr", "library"];
    let names = |p: &Path| {
        lower(p).starts_with(lower(&crate::settings::config_dir()))
            || p.components().any(|c| match c {
                Component::Normal(n) => {
                    let n = n.to_string_lossy().to_lowercase();
                    let n = n.trim_end_matches(['.', ' ']);
                    NAMES.contains(&n) || (!cfg!(windows) && UNIX.contains(&n)) || n.starts_with('.') || n.split('~').nth(1).is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
                }
                _ => false,
            })
    };
    names(p) || really(p).is_some_and(|r| names(&r))
}

/// Where a path leads through links and mapped drives: the nearest folder
/// that exists says.
fn really(p: &Path) -> Option<PathBuf> {
    p.ancestors().find_map(crate::labels::real_path)
}

fn lower(p: &Path) -> PathBuf {
    PathBuf::from(p.to_string_lossy().to_lowercase())
}

/// A whole drive, or a folder with someone's home, Windows or programs in it:
/// moving it moves those, and a copy has their keys and passwords.
fn holds_system(p: &Path) -> bool {
    const HOMES: &[&str] = &["USERPROFILE", "HOME", "SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "ProgramData", "APPDATA", "LOCALAPPDATA"];
    const INSIDE: &[&str] = &["AppData", ".ssh", "Windows", "Program Files", "ProgramData", "PowerShell", "WindowsPowerShell"];
    let mut keep: Vec<PathBuf> = HOMES.iter().filter_map(std::env::var_os).map(PathBuf::from).filter(|p| p.is_absolute()).collect();
    keep.push(crate::settings::config_dir());
    let real: Vec<PathBuf> = keep.iter().filter_map(|k| crate::labels::real_path(k)).collect();
    keep.extend(real);
    let above = |p: &Path| p.parent().is_none() || keep.iter().any(|k| lower(k).starts_with(lower(p)));
    above(p) || crate::labels::real_path(p).is_some_and(|r| above(&r)) || INSIDE.iter().any(|n| p.join(n).is_dir())
}

/// The files a call is about, and the folder they go to. "This PC" is a place
/// to look at, never one to put files.
fn call_paths(c: &Call) -> Result<(Vec<PathBuf>, Option<PathBuf>), Refusal> {
    let mut v: Vec<&str> = c.texts("paths");
    v.extend(c.text("path"));
    let from = v.into_iter().map(|p| plain(p).ok_or(NOT_A_PATH)).collect::<Result<_, _>>()?;
    let to = match c.text("folder") {
        Some("This PC") if c.command == "go_to" => None,
        f => f.map(|f| plain(f).ok_or(NOT_A_PATH)).transpose()?,
    };
    Ok((from, to))
}

fn ext(name: &str) -> String {
    Path::new(name.trim()).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn count(n: usize) -> String {
    format!("{n} item{}.", if n == 1 { "" } else { "s" })
}

/// "3 items. Photos holds 12."
fn what_goes(paths: &[PathBuf]) -> String {
    let mut s = count(paths.len());
    for p in paths.iter().filter(|p| p.is_dir()).take(20) {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        s.push_str(&match std::fs::read_dir(p) {
            Ok(d) => format!(" {name} holds {}.", d.take(10_000).count()),
            Err(_) => format!(" What's in {name} can't be read."),
        });
    }
    s
}

/// Changes when another file is at one of these paths, or something in the
/// folders does (the first few thousand items, outer ones first). Always 0 for
/// another computer: nothing looks there before the yes.
fn fingerprint(paths: &[PathBuf]) -> u64 {
    use std::hash::{Hash, Hasher};
    if paths.iter().any(|p| lead_away(p)) {
        return 0;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut born = std::collections::hash_map::DefaultHasher::new();
    let mut add = |p: &Path, m: std::io::Result<std::fs::Metadata>| {
        p.hash(&mut h);
        m.ok().map(|m| (m.len(), m.modified().ok(), m.created().ok(), m.is_dir())).hash(&mut h);
    };
    let mut folders = std::collections::VecDeque::new();
    for p in paths {
        // The link and what it leads to.
        add(p, p.symlink_metadata());
        add(p, p.metadata());
        if p.is_dir() {
            folders.push_back(p.clone());
        }
    }
    let mut left = 5000;
    while let Some(d) = folders.pop_front() {
        // A drive that goes away gives errors without end: stop at the first.
        for e in std::fs::read_dir(&d).into_iter().flatten().map_while(Result::ok).take(left) {
            left -= 1;
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                // Not its date: Windows brings that up to date in the listing
                // some time later. What's in it is looked at instead.
                // The date it was made does stay, and tells an empty one apart.
                add(&e.path(), Err(std::io::ErrorKind::Other.into()));
                e.metadata().ok().and_then(|m| m.created().ok()).hash(&mut born);
                folders.push_back(e.path());
            } else {
                add(&e.path(), e.metadata());
            }
        }
        if left == 0 {
            break;
        }
    }
    born.finish().hash(&mut h);
    h.finish()
}

/// The commands that change or run files.
fn on_files(c: &Call) -> bool {
    matches!(c.command.as_str(), "new_folder" | "rename" | "copy_to" | "move_to" | "recycle" | "delete_forever" | "open" | "picture_save_copy") || (c.command == "undo" && c.text("what") == Some("files"))
}

/// How long a call waits for a drive of this PC, and for another computer; for
/// both at once, not one after the other. A disk here can be starting up, or the
/// PC busy: that's no reason to refuse.
const WAITS: (Duration, Duration) = (Duration::from_secs(10), crate::dircache::WAIT);

const NOT_ANSWERING: Refusal = Refusal::new("not_answering", "That drive or the other computer isn't answering. It may be off, or still waking up: try again in a while.");

/// Each drive or shared folder these are on is there and answers soon. Calls
/// run on the window's thread, one after the other: one that waits for a
/// computer that's off holds up the window and every other call.
fn all_answer<'a>(paths: impl Iterator<Item = &'a PathBuf>, waits: (Duration, Duration), there: impl Fn(&Path) -> bool + Send + Sync + 'static) -> Result<(), Refusal> {
    let mut drives: Vec<PathBuf> = paths.filter_map(|p| p.ancestors().last()).map(Path::to_path_buf).collect();
    drives.sort();
    drives.dedup();
    let drives: Vec<_> = drives.into_iter().map(|d| if crate::shell::in_this_pc(&d) { (d, waits.0) } else { (d, waits.1) }).collect();
    let answers = crate::dircache::ask_each(&drives, there);
    if answers.contains(&Some(false)) {
        return Err(Refusal::new("no_drive", "That drive isn't there."));
    }
    if answers.contains(&None) {
        return Err(NOT_ANSWERING);
    }
    Ok(())
}

/// The same for links on this PC that lead to another computer.
fn links_answer<'a>(paths: impl Iterator<Item = &'a PathBuf>, wait: Duration, ask: impl Fn(&Path) + Send + Sync + 'static) -> Result<(), Refusal> {
    let away: Vec<PathBuf> = paths.filter(|p| !elsewhere(p) && lead_away(p)).cloned().collect();
    let answers = crate::dircache::ask_all(&away, wait, ask);
    if answers.contains(&None) { Err(NOT_ANSWERING) } else { Ok(()) }
}

/// What trees thinks of a call, apart from what's in its window.
fn judge(c: &Call) -> Verdict {
    let (from, to) = match call_paths(c) {
        Ok(p) => p,
        Err(r) => return Verdict::Refuse(r),
    };
    let command = c.command.as_str();
    let deletes = matches!(command, "recycle" | "delete_forever");
    // Only looking at a path on another computer already sends the user's sign-in
    // there. So nothing may, before the yes, nor follow a link that leads there.
    let mut far = from.iter().chain(&to).any(|p| elsewhere(p));
    if !far {
        if let Err(r) = all_answer(from.iter().chain(&to), WAITS, |d| d.metadata().is_ok()) {
            return Verdict::Refuse(r);
        }
        far = from.iter().chain(&to).any(|p| lead_away(p));
    }
    let mut why: Vec<String> = Vec::new();
    if far {
        if c.dry_run {
            return Verdict::Refuse(Refusal::new("no_dry_run", "No dry run for files on other computers."));
        }
        why.push("This is on another computer. Opening it sends your Windows sign-in there.".into());
        if deletes {
            why.push(count(from.len()));
        }
    } else if deletes {
        why.push(what_goes(&from));
    }
    if !far && on_files(c) && command != "open" {
        // Every path this makes or takes away.
        let mut all: Vec<PathBuf> = from.iter().chain(&to).cloned().collect();
        if let (Some(p), Some(n)) = (from.first(), c.text("name")) {
            all.push(p.with_file_name(n.trim()));
        }
        if all.iter().any(|p| touchy(p)) {
            why.push("This is in a folder that Windows or your programs use.".into());
        }
        if all.iter().any(|p| really(p).is_some_and(|r| elsewhere(&r))) {
            why.push("This is on another computer.".into());
        }
        if command != "new_folder" && from.iter().any(|p| holds_system(p)) {
            why.push("This has your own, Windows' or your programs' folders in it.".into());
        }
        if let Some(to) = to.as_ref().filter(|_| command != "new_folder") {
            let merged = from.iter().filter_map(|p| Some((p, to.join(p.file_name()?)))).find(|(p, d)| *p != d && p.is_dir() && d.is_dir());
            if let Some((_, d)) = merged {
                why.push(format!("There is already a folder {}; the two would be combined.", d.display()));
            }
        }
    }
    if command == "open" && (far || !from.iter().any(|p| p.is_dir())) {
        why.push("Opening a file can run a program.".into());
    }
    if let (Some(p), Some(n)) = (c.text("path"), c.text("name")) {
        // "v1.2" is a folder's name, not a kind; "x.{...}" makes it a special one.
        let folder = !far && from.first().is_some_and(|p| p.is_dir()) && !n.contains('{');
        if ext(p) != ext(n) && !folder {
            why.push("This changes what kind of file it is.".into());
        }
    }
    if why.is_empty() { Verdict::Allow } else { Verdict::Ask(Some(why.join(" "))) }
}

/// The person said yes to the files as they were. So agents change nothing
/// while a question about files is up, nor until their last copy, move or
/// delete, or the person's last delete, has ended; and none deletes while
/// trees is still moving files.
fn must_wait(c: &Call, asks: &[Call], hold: bool, any_jobs: bool) -> Option<Refusal> {
    if !on_files(c) || c.dry_run {
        return None;
    }
    if asks.iter().any(|a| a.id < c.id && on_files(a)) {
        return Some(QUESTION_OPEN);
    }
    let deletes = matches!(c.command.as_str(), "recycle" | "delete_forever");
    (hold || (deletes && any_jobs)).then_some(Refusal::new("busy", "trees is still copying, moving or deleting. Try again when running_jobs in state is 0."))
}

/// What a question was about when it was last checked: (fingerprint, how
/// often it changed), per call.
type Seen = std::collections::BTreeMap<u64, (u64, u32)>;

/// Put it in the question when the files aren't the ones it was asked about:
/// the yes was to other words then, and doesn't count.
fn note_changes(seen: &mut Seen, call: u64, now: u64, text: String) -> String {
    let s = seen.entry(call).or_insert((now, 0));
    if s.0 != now {
        *s = (now, s.1 + 1);
    }
    let n = s.1;
    // Far more than can come in before a question is answered and looked at
    // again: only one about files is open at a time.
    while seen.len() > 5000 {
        seen.pop_first();
    }
    match n {
        0 => text,
        1 => format!("{text} The files have changed since you were first asked."),
        n => format!("{text} The files have changed {n} times since you were first asked."),
    }
}

/// trees, as the commands see it.
struct Hands<'a>(&'a mut App, &'a egui::Context);

impl Host for Hands<'_> {
    fn state(&mut self) -> Value {
        let a = &*self.0;
        let t = a.tab_ref();
        let place = |t: &Tab| match &t.loc {
            Location::Shelf(s) => format!("Shelf: {}", s.name),
            l => l.folder().map(|p| p.display().to_string()).unwrap_or_else(|| "This PC".into()),
        };
        json!({
            "tabs": a.tabs.iter().map(|t| json!({"title": t.title(), "folder": place(t)})).collect::<Vec<_>>(),
            "active_tab": a.active,
            "folder": place(t),
            "loading": t.loading.is_some(),
            "items": t.visible.len(),
            "search": t.search.as_ref().map(|s| json!({"text": s.query, "everywhere": s.everywhere, "done": s.done.load(std::sync::atomic::Ordering::Acquire)})),
            "selected": t.selected_entries().iter().take(100).map(|e| e.path.display().to_string()).collect::<Vec<_>>(),
            "selected_count": t.selection_stats().count,
            "view": {"view": if a.settings.view == ViewMode::Grid { "grid" } else { "details" }, "tile": a.settings.tile,
                "sort": sort_name(a.settings.sort.key), "descending": a.settings.sort.descending,
                "show_hidden": a.settings.show_hidden, "show_extensions": a.settings.show_extensions},
            "drives": a.drives.iter().map(|d| d.mount.display().to_string()).collect::<Vec<_>>(),
            "pinned": a.settings.pinned,
            "tags": a.labels.tags.iter().map(|t| t.0.name.as_str()).collect::<Vec<_>>(),
            "shelves": a.settings.shelves.iter().map(|s| json!({"name": s.name, "folders": s.folders, "files": s.files, "tag": s.tag, "save_to": s.target()})).collect::<Vec<_>>(),
            "picture": a.picture_state(),
            "running_jobs": a.jobs.len(),
            "can_undo": a.undo.last().map(|u| u.1.label()),
        })
    }

    fn check(&mut self, c: &Call) -> Verdict {
        let asks: Vec<Call> = self.0.agent.surface.asks().into_iter().map(|a| a.call).collect();
        let running = |deletes: bool| self.0.jobs.iter().any(|j| !j.finished.load(std::sync::atomic::Ordering::Acquire) && (!deletes || matches!(j.kind, OpKind::Recycle | OpKind::Delete | OpKind::Undo)));
        // The person's own deletes count like an agent's, from the question on.
        let hold = !self.0.agent.jobs.is_empty() || running(true);
        if on_files(c) && !c.dry_run && self.0.confirm.is_some() {
            return Verdict::Refuse(QUESTION_OPEN);
        }
        if let Some(r) = must_wait(c, &asks, hold, running(false)) {
            return Verdict::Refuse(r);
        }
        let v = self.look(c);
        let (now, ui) = (self.0.now, &self.0.agent);
        if matches!(v, Verdict::Ask(_)) && !c.dry_run && !ui.seen.contains_key(&c.id) && !ui.asked.contains_key(&c.id) && ui.no_until.get(&c.client).is_some_and(|t| now < *t) {
            return Verdict::Refuse(Refusal::new("said_no", "The user just said no to something. Wait half a minute before asking for anything else."));
        }
        match v {
            Verdict::Ask(Some(text)) if !c.dry_run => {
                if !on_files(c) {
                    // Kept apart: any number of these can't push out a question about files.
                    return Verdict::Ask(Some(note_changes(&mut self.0.agent.asked, c.id, 0, text)));
                }
                if c.command == "undo" {
                    // Another change to undo on top: that's another question.
                    let n = self.0.undo.last().map_or(0, |u| u.0);
                    return Verdict::Ask(Some(note_changes(&mut self.0.agent.seen, c.id, n, text)));
                }
                let from = call_paths(c).map(|p| p.0).unwrap_or_default();
                Verdict::Ask(Some(note_changes(&mut self.0.agent.seen, c.id, fingerprint(&from), text)))
            }
            v => v,
        }
    }

    fn run(&mut self, c: &Call) -> Result<Ran, Refusal> {
        self.act(c)
    }
}

impl Hands<'_> {
    fn look(&mut self, c: &Call) -> Verdict {
        if c.command == "undo" && c.text("what") == Some("files") {
            // It may be the user's own change.
            return match self.0.undo.last() {
                Some((_, u)) => Verdict::Ask(Some(format!("{}.", u.label()))),
                None => Verdict::Refuse(Refusal::new("nothing_to_undo", "There is nothing to undo.")),
            };
        }
        if c.command == "open_shelf" && self.0.shelf_named(c.text("shelf").unwrap_or_default()).is_some_and(|s| any_lead_away(&s.folders.iter().chain(&s.files).cloned().collect::<Vec<_>>(), WAITS.0)) {
            return Verdict::Ask(Some("Something on this shelf is on another computer. Opening it sends your Windows sign-in there.".into()));
        }
        judge(c)
    }

    fn act(&mut self, c: &Call) -> Result<Ran, Refusal> {
        let (a, ctx) = (&mut *self.0, self.1);
        let (paths, to) = call_paths(c)?;
        // Those on other computers weren't looked at before the yes.
        all_answer(paths.iter().chain(&to), WAITS, |d| d.metadata().is_ok())?;
        links_answer(paths.iter().chain(&to), WAITS.1, |p| drop(p.metadata()))?;
        let first = paths.first().or(to.as_ref()).cloned();
        let there = |p: &PathBuf| if p.symlink_metadata().is_ok() { Ok(()) } else { Err(GONE) };
        let folder = |p: &PathBuf| if p.is_dir() { Ok(()) } else { Err(Refusal::new("not_a_folder", "There is no folder at that path.")) };
        let ok = || Ok(json!("ok").into());
        match c.command.as_str() {
            "list" => {
                let t = a.tab_ref();
                let from = c.int("from").unwrap_or(0) as usize;
                let limit = c.int("limit").unwrap_or(200) as usize;
                let files: Vec<Value> = (from..t.visible.len()).take(limit).filter_map(|i| t.visible_entry(i)).map(|e| {
                    let time = e.modified.and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs());
                    json!({"path": e.path.display().to_string(), "folder": e.is_dir, "size": e.size, "modified": time, "selected": t.selected.contains(&e.path)})
                }).collect();
                return Ok(json!({"files": files, "total": t.visible.len(), "loading": t.loading.is_some()}).into());
            }
            "go_to" => {
                let loc = match first {
                    Some(p) => {
                        folder(&p)?;
                        Location::Folder(p)
                    }
                    None => Location::Computer,
                };
                a.apply(Action::Navigate(loc), ctx);
            }
            "go" => match c.text("where") {
                Some("back") => a.tab().go_back(ctx),
                Some("forward") => a.tab().go_forward(ctx),
                _ => a.tab().go_up(ctx),
            },
            "open_tab" => {
                let p = first.ok_or(NOT_A_PATH)?;
                folder(&p)?;
                a.apply(Action::OpenNewTab(p), ctx);
                a.active = a.tabs.len() - 1;
            }
            "close_tab" | "switch_tab" => {
                let i = c.int("tab").unwrap_or(-1) as usize;
                if i >= a.tabs.len() {
                    return Err(NO_TAB);
                }
                if c.command == "switch_tab" {
                    a.active = i;
                } else if a.tabs.len() == 1 {
                    return Err(Refusal::new("last_tab", "The last tab stays open."));
                } else {
                    a.close_tab(i);
                }
            }
            "select" => {
                let t = a.tab();
                let shown: std::collections::HashSet<PathBuf> = (0..t.visible.len()).filter_map(|i| t.visible_entry(i)).map(|e| e.path.clone()).collect();
                if !paths.iter().all(|p| shown.contains(p)) {
                    return Err(Refusal::new("not_shown", "Only files the active tab shows can be selected; see list."));
                }
                t.scroll_to = paths.first().and_then(|p| (0..t.visible.len()).find(|i| t.visible_entry(*i).is_some_and(|e| e.path == *p)));
                t.selected = paths.into_iter().collect();
            }
            "search" => {
                a.sui.everywhere = c.flag("everywhere").unwrap_or(false);
                a.tab().filter = c.text("text").unwrap_or_default().to_string();
                a.start_typed_search(ctx);
            }
            "set_view" => {
                let s = &mut a.settings;
                match c.text("view") {
                    Some("grid") => s.view = ViewMode::Grid,
                    Some(_) => s.view = ViewMode::Details,
                    None => {}
                }
                s.tile = c.number("tile").map_or(s.tile, |t| t as f32);
                s.show_extensions = c.flag("show_extensions").unwrap_or(s.show_extensions);
                s.show_hidden = c.flag("show_hidden").unwrap_or(s.show_hidden);
                if let Some(k) = c.text("sort") {
                    s.extra_sort = None;
                    s.sort.key = SORTS.iter().find(|x| x.0 == k).map_or(SortKey::Name, |x| x.1);
                }
                s.sort.descending = c.flag("descending").unwrap_or(s.sort.descending);
                let (sort, hidden) = (s.sort, s.show_hidden);
                for t in &mut a.tabs {
                    t.refilter(hidden);
                    t.resort(sort, hidden);
                }
                a.save_soon();
            }
            "new_folder" => {
                let p = first.ok_or(NOT_A_PATH)?;
                folder(&p.parent().map(Path::to_path_buf).ok_or(NOT_A_PATH)?)?;
                if p.symlink_metadata().is_ok() {
                    return Err(Refusal::new("exists", "There is already something with that name."));
                }
                std::fs::create_dir(&p).map_err(|e| FAILED.detail(e.to_string()))?;
                a.undo.push(Undo::Created(p));
                a.refresh_tabs();
            }
            "rename" => {
                let p = first.ok_or(NOT_A_PATH)?;
                there(&p)?;
                a.let_go_below(std::slice::from_ref(&p));
                let new = fileops::rename(&p, c.text("name").unwrap_or_default().trim()).map_err(|e| Refusal::new("cant_rename", "It can't have that name: the name is taken or not allowed, or the file is in use.").detail(format!("{e:#}")))?;
                a.thumbs.forget(&p);
                if new != p {
                    let undo = a.undo.push(Undo::Renamed { from: p.clone(), to: new.clone() });
                    a.shelves_follow_now(p, new.clone(), undo, ctx);
                }
                a.refresh_tabs();
                return Ok(json!({"path": new.display().to_string()}).into());
            }
            "copy_to" | "move_to" => {
                let to = to.ok_or(NOT_A_PATH)?;
                folder(&to)?;
                paths.iter().try_for_each(there)?;
                let kind = if c.command == "copy_to" { OpKind::Copy } else { OpKind::Move };
                return Ok(a.agent_job(c, kind, paths, Some(to)));
            }
            "recycle" | "delete_forever" => {
                paths.iter().try_for_each(there)?;
                if paths.iter().any(|p| p.parent().is_none()) {
                    return Err(Refusal::new("a_drive", "A whole drive can't be deleted."));
                }
                if c.dry_run {
                    return Ok(json!({"would_delete": what_goes(&paths)}).into());
                }
                a.hover_stop_if_in(&paths);
                let kind = if c.command == "recycle" { OpKind::Recycle } else { OpKind::Delete };
                return Ok(a.agent_job(c, kind, paths, None));
            }
            "tag" => {
                paths.iter().try_for_each(there)?;
                let name = crate::labels::fold(c.text("tag").unwrap_or_default());
                let id = a.labels.tags.iter().find(|t| crate::labels::fold(&t.0.name) == name).map(|t| t.0.id).ok_or(Refusal::new("no_such_tag", "There is no tag with that name; see state."))?;
                a.labels.set_tag_on(&paths, id, c.flag("on").unwrap_or(true)).map_err(|e| FAILED.detail(e))?;
            }
            "open_shelf" => {
                let id = a.shelf_named(c.text("shelf").unwrap_or_default()).ok_or(NO_SHELF)?.id;
                a.open_shelf(id, false, ctx);
            }
            "put_on_shelf" => {
                paths.iter().try_for_each(there)?;
                let name = c.text("shelf").unwrap_or_default().trim();
                if name.is_empty() {
                    return Err(Refusal::new("no_name", "A shelf needs a name."));
                }
                let id = match a.shelf_named(name) {
                    Some(s) => s.id,
                    None => a.new_shelf(name),
                };
                a.put_on_shelf(id, shelves::Put::sort(paths), ctx);
            }
            "take_off_shelf" => {
                let id = a.shelf_named(c.text("shelf").unwrap_or_default()).ok_or(NO_SHELF)?.id;
                a.take_off_shelf(id, &paths, ctx);
            }
            c if c.starts_with("picture_") && a.picture_busy() => return Err(Refusal::new("user_busy", "The user is in the middle of a change or a question in the picture. Try again later.")),
            "picture_open" | "picture_close" if a.picture_unsaved() && first.as_deref().is_none_or(|p| Some(p) != a.picture_path()) => return Err(UNSAVED),
            "picture_open" => {
                let p = first.ok_or(NOT_A_PATH)?;
                there(&p)?;
                if !App::opens_here(&p) || p.is_dir() {
                    return Err(Refusal::new("not_a_picture", "trees can show JPG, PNG, GIF, WebP and BMP."));
                }
                if !a.open_picture(p, ctx) {
                    return Err(UNSAVED);
                }
            }
            "picture_draw" => {
                use super::pictures::drawing::{Style, Tool, Wanted};
                let n = |k: &str| c.number(k).unwrap_or_default() as f32;
                let mut style = Style::default();
                if let Some(hex) = c.text("color") {
                    let v = hex.strip_prefix('#').filter(|h| h.len() == 6 && h.chars().all(|c| c.is_ascii_hexdigit())).and_then(|h| u32::from_str_radix(h, 16).ok());
                    let v = v.ok_or(Refusal::new("bad_values", "A color looks like #e62828."))?;
                    style.color = [(v >> 16) as u8, (v >> 8) as u8, v as u8];
                }
                style.thick = c.number("thickness").map_or(style.thick, |v| v as f32);
                style.filled = c.flag("filled").unwrap_or(false);
                let tool = match c.text("shape").unwrap_or_default() {
                    "line" => Tool::Pen,
                    "arrow" => Tool::Arrow,
                    "box" => Tool::Box,
                    "oval" => Tool::Oval,
                    "text" => Tool::Text,
                    _ => Tool::BlackOut,
                };
                let text = c.text("text").unwrap_or_default();
                if tool == Tool::Text && text.trim().is_empty() {
                    return Err(Refusal::new("no_text", "Say what the text is."));
                }
                let blend = c.text("blend").and_then(|b| crate::layers::BLENDS.into_iter().find(|x| x.label().eq_ignore_ascii_case(b))).unwrap_or(crate::layers::Blend::Normal);
                let w = Wanted { tool, from: [n("left"), n("top")], to: [n("right"), n("bottom")], text, style, opacity: c.number("opacity").unwrap_or(100.0) as f32, blend };
                a.draw_wanted(w).ok_or(NO_PICTURE)?.map_err(|e| Refusal::new("bad_values", e))?;
                return Ok(a.picture_state().into());
            }
            "picture_add" => {
                let p = first.ok_or(NOT_A_PATH)?;
                there(&p)?;
                if !App::opens_here(&p) || p.is_dir() {
                    return Err(Refusal::new("not_a_picture", "trees can show JPG, PNG, GIF, WebP and BMP."));
                }
                if !a.add_picture_layer(p, ctx) {
                    return Err(NO_PICTURE);
                }
            }
            "picture_layer" => {
                forget_typed(ctx);
                let (id, what) = (c.int("id").unwrap_or_default() as u64, c.text("change").unwrap_or_default());
                let mut there = false;
                a.change_picture(|e| { there = super::pictures::drawing::arrange(e, id, what); Ok(()) }).ok_or(NO_PICTURE)?.ok();
                if !there {
                    return Err(Refusal::new("no_layer", "There is no layer with that id; see state."));
                }
                return Ok(a.picture_state().into());
            }
            "picture_change" => {
                forget_typed(ctx);
                use crate::picture::Edit;
                let auto = if c.text("change") == Some("auto_color") { a.picture_auto().ok_or(NO_PICTURE)? } else { Default::default() };
                let f: &dyn Fn(&mut Edit) = match c.text("change").unwrap_or_default() {
                    "turn_left" => &Edit::turn_left,
                    "turn_right" => &Edit::turn_right,
                    "flip_across" => &Edit::flip_across,
                    "flip_down" => &Edit::flip_down,
                    "auto_color" => &|e: &mut Edit| e.tone = auto,
                    "reset_color" => &|e: &mut Edit| e.tone = Default::default(),
                    "reset" => &|e: &mut Edit| *e = Edit::default(),
                    back => {
                        if !a.picture_history(back == "undo").ok_or(NO_PICTURE)? {
                            return Err(Refusal::new("nothing_there", "There is nothing to undo or redo."));
                        }
                        return Ok(a.picture_state().into());
                    }
                };
                a.change_picture(|e| { f(e); Ok(()) }).ok_or(NO_PICTURE)?.map_err(|e| FAILED.detail(format!("{e:#}")))?;
                return Ok(a.picture_state().into());
            }
            "picture_crop" | "picture_straighten" | "picture_resize" | "picture_color" => {
                forget_typed(ctx);
                let n = |k: &str| c.number(k).unwrap_or_default();
                let side = |k: &str| c.int(k).and_then(|v| u32::try_from(v).ok()).unwrap_or_default();
                a.change_picture(|e| match c.command.as_str() {
                    "picture_crop" => e.crop([n("left") as f32, n("top") as f32, n("right") as f32, n("bottom") as f32]),
                    "picture_color" => {
                        for s in crate::tone::SLIDERS {
                            if let Some(v) = c.number(s.id()) {
                                e.tone.set(s, v as f32);
                            }
                        }
                        Ok(())
                    }
                    "picture_resize" => e.resize(Some((side("width"), side("height")))),
                    _ => {
                        e.straighten(n("degrees") as f32);
                        Ok(())
                    }
                })
                .ok_or(NO_PICTURE)?
                .map_err(|e| Refusal::new("bad_values", "Those values don't fit the picture.").detail(format!("{e:#}")))?;
                return Ok(a.picture_state().into());
            }
            "picture_save_copy" => {
                if first.as_deref() != a.picture_path() {
                    return Err(NO_PICTURE);
                }
                a.save_picture_copy(c.text("kind").unwrap_or_default(), ctx).ok_or(NO_PICTURE)?.map_err(|e| FAILED.detail(e))?;
            }
            "picture_close" => {
                if !a.close_picture(ctx) {
                    return Err(UNSAVED);
                }
            }
            "undo" if c.text("what") == Some("layout") => {
                a.agent.layout.value = a.agent.before.pop().ok_or(Refusal::new("nothing_to_undo", "There is nothing to undo."))?;
                a.use_layout();
            }
            "undo" => {
                let u = a.undo.take(None).ok_or(Refusal::new("nothing_to_undo", "There is nothing to undo."))?;
                let j = a.start_undo(u, Some(a.undo.taken));
                return Ok(a.agent_waits(c, j));
            }
            "open" => {
                let p = first.ok_or(NOT_A_PATH)?;
                there(&p)?;
                a.apply(Action::Open(p), ctx);
            }
            _ => {
                let ui = &mut a.agent;
                let old = ui.layout.value.clone();
                let answer = ui.layout.value.run(&ui.panels, c).unwrap_or(Err(Refusal::new("unknown_command", "There is no such command.")))?;
                if ui.layout.value != old {
                    ui.before.push(old);
                    if ui.before.len() > 50 {
                        ui.before.remove(0);
                    }
                    a.use_layout();
                }
                return Ok(answer.into());
            }
        }
        ok()
    }
}

const SORTS: &[(&str, SortKey)] = &[("name", SortKey::Name), ("modified", SortKey::Modified), ("type", SortKey::Type), ("size", SortKey::Size), ("created", SortKey::Created)];

fn sort_name(k: SortKey) -> &'static str {
    SORTS.iter().find(|x| x.1 == k).map_or("name", |x| x.0)
}

/// The change log's name for something the person did.
pub fn log_name(a: &Action) -> Option<&'static str> {
    Some(match a {
        Action::CommitRename => "rename",
        Action::Recycle(_) => "recycle",
        Action::DeleteForever(_) => "delete_forever",
        Action::Paste | Action::DropOn { .. } => "copy_or_move",
        Action::Undo | Action::UndoToast(_) => "undo",
        Action::NewFolder => "new_folder",
        Action::NewTextFile => "new_text_file",
        Action::TagFiles { .. } | Action::Untag { .. } => "tag",
        Action::PutOnShelf { .. } | Action::TakeOffShelf { .. } => "shelf",
        _ => return None,
    })
}

impl App {
    fn refresh_tabs(&mut self) {
        let now = self.now;
        for t in &mut self.tabs {
            t.dirty_since.get_or_insert(now);
        }
    }

    fn agent_job(&mut self, c: &Call, kind: OpKind, paths: Vec<PathBuf>, to: Option<PathBuf>) -> Ran {
        let j = self.start_job(kind, paths, to);
        self.agent_waits(c, j)
    }

    /// The agent gets its answer when the job ends.
    fn agent_waits(&mut self, c: &Call, j: Arc<Progress>) -> Ran {
        self.agent.jobs.push(AgentJob { call: c.id, client: c.client.clone(), job: j, asking: None });
        Ran::Later
    }

    /// Once a frame: run what agents asked for, and tell them what happened.
    pub(super) fn agent_tick(&mut self, ctx: &egui::Context) {
        if self.settings.agent_on != self.agent.server.is_some() && self.agent.problem.is_none() {
            self.start_or_stop_agents();
        }
        let surface = self.agent.surface.clone();
        surface.poll(&mut Hands(self, ctx));
        let done = |j: &Progress| j.finished.load(std::sync::atomic::Ordering::Acquire);
        self.agent.jobs.retain(|AgentJob { call, job: j, .. }| {
            if !done(j) {
                return true;
            }
            let errors = j.errors.lock().unwrap().clone();
            let n = j.done.lock().unwrap().len();
            surface.emit("job_finished", json!({"done": n, "problems": errors.len()}));
            // Why is for the person: it's in the toast, and in the log here.
            let r = if j.cancel.load(std::sync::atomic::Ordering::Relaxed) { Err(Refusal::new("cancelled", "The user stopped it; some of it may be done. Look at the folder.")) } else if errors.is_empty() { Ok(json!({"done": n})) } else { Err(Refusal::new("partly_done", "Not everything worked; look at the folder. The user can see why in the app.").detail(errors.join("\n"))) };
            surface.complete(*call, r);
            false
        });
        let at = self.tab_ref().loc.clone();
        if self.agent.was_at.as_ref() != Some(&at) {
            surface.emit("folder_opened", json!({"folder": at.folder().map(|p| p.display().to_string())}));
            self.agent.was_at = Some(at);
        }
        if !self.agent.jobs.is_empty() || !surface.asks().is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        self.layout_tick(ctx);
    }

    fn start_or_stop_agents(&mut self) {
        let ui = &mut self.agent;
        if !self.settings.agent_on {
            // Refuses whatever agents still have waiting.
            ui.server = None;
            return;
        }
        let started = std::fs::create_dir_all(folder()).and_then(|_| Clients::load(&folder())).and_then(|c| Ok((c, Server::start(ui.surface.clone(), &folder())?)));
        match started {
            Ok((c, s)) => (ui.clients, ui.server) = (Some(c), Some(s)),
            Err(e) => ui.problem = Some(format!("Agent access couldn't start: {e}")),
        }
    }

    // ------------------------------------------------------------- layout

    /// trees is closing: save a change that hasn't settled yet.
    pub(super) fn save_layout_now(&mut self) {
        self.layout_from_settings();
        if self.agent.save_at.take().is_some() {
            self.agent.layout.save();
        }
    }

    fn layout_from_settings(&mut self) {
        let s = &self.settings;
        let ui = &mut self.agent;
        let old = ui.layout.value.clone();
        let _ = ui.layout.value.set_hidden(&ui.panels, "preview", !s.preview_pane);
        let _ = ui.layout.value.resize(&ui.panels, "places", s.sidebar_width);
        let _ = ui.layout.value.resize(&ui.panels, "preview", s.pane_width);
        if ui.layout.value != old {
            ui.save_at = Some(self.now + 1.0);
        }
    }

    /// Keep the layout, its file and the settings the rest of trees reads
    /// (preview pane, widths) the same, whichever of them changed.
    fn layout_tick(&mut self, ctx: &egui::Context) {
        // The file wins over the settings, at the start too.
        match self.agent.layout.poll() {
            Some(News::Loaded(_)) => {
                let ui = &mut self.agent;
                let gone = ui.layout.value.normalize(&ui.panels);
                if let Some(g) = gone.first() {
                    let g = format!("layout.toml: {}", visible_text(g));
                    self.toast(truncate(&g, 160));
                }
                self.layout_to_settings();
                ctx.request_repaint();
            }
            Some(News::Broken(e)) => self.toast(format!("layout.toml can't be used: {}", truncate(e.lines().next().unwrap_or_default(), 120))),
            Some(News::NotSaved(e)) => self.toast(format!("The layout wasn't saved: {e}.")),
            None => {}
        }
        self.layout_from_settings();
        let ui = &mut self.agent;
        // Only when it settles: not for every pixel of a drag.
        if ui.save_at.is_some_and(|t| self.now >= t) {
            ui.save_at = None;
            ui.layout.save();
        } else if ui.save_at.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(300));
        }
    }

    fn layout_to_settings(&mut self) {
        let l = &self.agent.layout.value;
        let s = &mut self.settings;
        s.preview_pane = l.slot("preview").is_some_and(|p| !p.hidden);
        s.sidebar_width = l.slot("places").and_then(|p| p.size).unwrap_or(s.sidebar_width);
        s.pane_width = l.slot("preview").and_then(|p| p.size).unwrap_or(s.pane_width);
        self.agent.resized = true;
        self.save_soon();
    }

    /// The layout was changed here: show it and save it.
    pub(super) fn use_layout(&mut self) {
        self.layout_to_settings();
        self.agent.save_at = Some(self.now);
    }

    /// The panels to draw at one side, outermost first.
    pub(super) fn panels_at(&self, region: &str) -> Vec<String> {
        let mut v: Vec<String> = self.agent.layout.value.shown(region).iter().map(|s| s.panel.clone()).collect();
        if matches!(region, "right" | "bottom") {
            v.reverse();
        }
        v
    }

    pub(super) fn move_panel(&mut self, panel: &str, region: &str, place: usize) {
        let ui = &mut self.agent;
        if ui.layout.value.move_to(&ui.panels, panel, region, place).is_ok() {
            self.use_layout();
        }
    }

    /// The top edge of a side panel: drag it to the other side of the window.
    pub(super) fn panel_grip(&mut self, ui: &mut egui::Ui, panel: &str) {
        let th = self.theme;
        // In the margin: it takes no room, and what's in the panel wins.
        let top = ui.max_rect();
        let r = egui::Rect::from_min_max(egui::pos2(top.left(), top.top() - 4.0), egui::pos2(top.right(), top.top() + 6.0));
        let resp = ui.interact(r, ui.id().with("grip"), Sense::click_and_drag());
        let resp = resp.on_hover_cursor(egui::CursorIcon::Grab).on_hover_text("Drag to the other side of the window");
        if resp.hovered() || resp.dragged() {
            for i in -1..=1 {
                ui.painter().circle_filled(r.center() + vec2(i as f32 * 7.0, 0.0), 1.8, th.text_faint);
            }
        }
        let screen = ui.ctx().screen_rect();
        let Some(p) = resp.interact_pointer_pos() else { return };
        let (region, place) = side_at(p.x, screen.left(), screen.width());
        if resp.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            let x = if region == "left" { screen.left() } else { screen.right() - 6.0 };
            let mark = egui::Rect::from_min_size(egui::pos2(x, screen.top()), vec2(6.0, screen.height()));
            ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("panel-drop"))).rect_filled(mark, CornerRadius::ZERO, th.accent);
        }
        if resp.drag_stopped() {
            self.move_panel(panel, region, place);
        }
    }

    pub(super) fn panels_menu(&mut self, ui: &mut egui::Ui) {
        ui.menu_button("Panels", |ui| {
            for (panel, name, sides) in [("places", "Places", ["left", "right"]), ("preview", "Preview", ["left", "right"]), ("toolbar", "Toolbar", ["top", "bottom"]), ("status", "Status bar", ["top", "bottom"])] {
                ui.horizontal(|ui| {
                    ui.label(name);
                    for side in sides {
                        let on = self.agent.layout.value.regions.get(side).is_some_and(|s| s.iter().any(|s| s.panel == panel));
                        if ui.selectable_label(on, side).clicked() && !on {
                            self.move_panel(panel, side, usize::MAX);
                        }
                    }
                });
            }
            ui.separator();
            if ui.button("Put everything back").clicked() {
                self.agent.layout.value = Layout::new(&self.agent.panels);
                self.use_layout();
                ui.close_menu();
            }
            if ui.button("Show layout.toml").clicked() {
                self.actions.push(Action::Reveal(crate::settings::config_dir().join("layout.toml")));
                ui.close_menu();
            }
        });
    }

    // ------------------------------------------------------------ windows

    /// Who started a job that asks "Replace or skip?", if an agent did, and
    /// whether the question has been up long enough to be answered.
    pub(super) fn agent_conflict(&mut self, job: &Arc<Progress>, about: &(PathBuf, PathBuf), focused: bool) -> Option<(String, bool)> {
        let now = self.now;
        let j = self.agent.jobs.iter_mut().find(|j| Arc::ptr_eq(&j.job, job))?;
        if !focused || j.asking.as_ref().is_none_or(|a| a.0 != *about) {
            j.asking = Some((about.clone(), now));
        }
        Some((j.client.clone(), j.asking.as_ref().is_some_and(|a| now - a.1 >= READ_FIRST)))
    }

    /// Something else is in front of the question, or trees isn't in front:
    /// it has to be read again before a click counts.
    pub(super) fn agent_question_hidden(&mut self) {
        self.agent.shown = None;
    }

    /// An agent's question. Only this can answer it.
    pub(super) fn agent_question(&mut self, ctx: &egui::Context) {
        let Some(ask) = self.agent.surface.asks().into_iter().next() else {
            self.agent.shown = None;
            return;
        };
        if !ctx.input(|i| i.focused) {
            self.agent.shown = None;
        }
        if self.agent.shown.is_none() {
            // This Esc closed what was in front.
            ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
        }
        let since = match self.agent.shown {
            Some((id, t)) if id == ask.id => t,
            _ => {
                self.agent.shown = Some((ask.id, self.now));
                self.now
            }
        };
        let ready = self.now - since >= READ_FIRST;
        let answer = question(ctx, &self.theme, &ask, ready);
        if let Some(yes) = answer {
            self.agent.surface.answer(ask.id, yes);
            if !yes {
                self.agent.no_until.insert(ask.call.client.clone(), self.now + AFTER_NO);
            }
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }

    pub(super) fn agent_window(&mut self, ctx: &egui::Context) {
        if !self.agent.open {
            return;
        }
        let th = self.theme;
        let mut open = true;
        let mut forget = None;
        let mut allow = None;
        let screen = ctx.screen_rect().size();
        egui::Window::new("Agent access").open(&mut open).default_width(480.0).max_width(screen.x - 40.0).max_height(screen.y - 80.0).vscroll(true).show(ctx, |ui| {
            let mut on = self.settings.agent_on;
            if ui.checkbox(&mut on, "Let agents use trees").changed() {
                self.settings.agent_on = on;
                self.agent.problem = None;
                self.save_soon();
            }
            ui.label(RichText::new("Agents you allow can look around, search, copy, move and rename. Deleting, opening files and changing anything in system folders asks you first. Sharing and this window are always yours alone.").color(th.text_weak));
            if let Some(p) = &self.agent.problem {
                ui.label(RichText::new(p).color(th.warn));
            }
            if self.agent.server.is_none() {
                return;
            }
            ui.separator();
            for a in self.agent.clients.iter().flat_map(|c| &c.list) {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&a.client.name).strong());
                    ui.label(RichText::new(match a.client.level {
                        Level::Read => "can look",
                        Level::Change => "can look and change",
                        _ => "can also ask to delete",
                    }).color(th.text_weak));
                    if ui.button("Copy setup command").on_hover_text("Paste it in a terminal to add trees to Claude Code").clicked() {
                        ui.ctx().copy_text(setup_command(&a.client.name));
                    }
                    if ui.button("Remove").clicked() {
                        forget = Some(a.client.name.clone());
                    }
                });
            }
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.agent.name).hint_text("New agent's name").desired_width(150.0));
                let name = self.agent.name.trim().to_string();
                let fine = name.len() <= 40 && !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                for (text, level) in [("Look", Level::Read), ("Look and change", Level::Change), ("Also ask to delete", Level::Destructive)] {
                    if ui.add_enabled(fine, egui::Button::new(text)).clicked() {
                        allow = Some((name.clone(), level));
                    }
                }
            });
            ui.separator();
            ui.label(RichText::new("Latest").color(th.text_faint));
            for e in self.agent.surface.log().iter().rev().take(30) {
                let when = chrono::DateTime::from_timestamp(e.time as i64, 0).map(|t| t.with_timezone(&chrono::Local).format("%-I:%M %p").to_string()).unwrap_or_default();
                let r = ui.label(format!("{when}  {}: {} ({})", if e.actor == "user" { "you" } else { &e.actor }, e.command, e.outcome));
                r.on_hover_text(visible_text(&format!("{}{}", e.args, e.user_detail.as_ref().map(|d| format!("\n{d}")).unwrap_or_default())));
            }
        });
        self.agent.open = open;
        if let Some(c) = &mut self.agent.clients {
            let r = match (&forget, &allow) {
                (Some(n), _) => c.forget(n),
                (_, Some((n, l))) => c.allow(n, *l).map(|_| ()),
                _ => Ok(()),
            };
            if let (true, Some(s)) = (forget.is_some() || allow.is_some(), &self.agent.server) {
                s.refresh();
            }
            match r {
                Err(e) => self.toast(format!("That wasn't saved: {e}")),
                Ok(()) if allow.is_some() => self.agent.name.clear(),
                Ok(()) => {}
            }
        }
    }
}

/// Draw one question; the person's answer, if they gave it this frame.
fn question(ctx: &egui::Context, th: &Theme, ask: &agent_surface::Ask, ready: bool) -> Option<bool> {
    let mut answer = None;
    modal(ctx, th, "agent-ask", |ui| {
        // Everything from the agent is shown as plain text, all of it.
        ui.heading(format!("{} asks", ask.call.client));
        ui.add_space(6.0);
        ui.label(RichText::new(&ask.description).strong().color(th.text));
        ui.add_space(6.0);
        // The buttons stay in the window, however much there is to read.
        egui::ScrollArea::vertical().max_height((ctx.screen_rect().height() * 0.4).max(80.0)).show(ui, |ui| {
            if let Some(d) = &ask.detail {
                ui.add(egui::Label::new(RichText::new(visible_text(d)).color(th.warn)).wrap());
                ui.add_space(6.0);
            }
            for (k, v) in &ask.call.args {
                let lines: Vec<String> = match v {
                    Value::Array(l) => l.iter().map(|x| x.as_str().unwrap_or_default().to_string()).collect(),
                    Value::String(s) => vec![s.clone()],
                    v => vec![v.to_string()],
                };
                ui.label(RichText::new(k).color(th.text_faint));
                for l in lines {
                    ui.add(egui::Label::new(RichText::new(visible_text(&l)).color(th.text)).wrap());
                }
            }
        });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let color = if ask.level == Level::Destructive { th.danger } else { th.accent };
            if ui.add_enabled(ready, egui::Button::new(RichText::new("Allow this once").color(Color32::WHITE)).fill(color)).clicked_by(egui::PointerButton::Primary) {
                answer = Some(true);
            }
            if ui.button("Don't allow").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                answer = Some(false);
            }
        });
    });
    answer
}

/// Which side a dragged panel goes to, and its place there: near the edge is
/// outermost.
fn side_at(x: f32, left: f32, width: f32) -> (&'static str, usize) {
    let f = (x - left) / width.max(1.0);
    match f {
        f if f < 0.1 => ("left", 0),
        f if f < 0.5 => ("left", usize::MAX),
        f if f < 0.9 => ("right", 0),
        _ => ("right", usize::MAX),
    }
}

/// Text from an agent with nothing hidden in it: characters that turn text
/// around or don't show could make a name look like another one.
fn visible_text(s: &str) -> String {
    // Fillers that take up room but show nothing, and the tag characters.
    let blank = |c| matches!(c, '\u{200b}'..='\u{200f}' | '\u{2060}'..='\u{206f}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{2800}' | '\u{3164}' | '\u{ffa0}' | '\u{e0000}'..='\u{e007f}');
    s.chars().map(|c| if c != '\n' && (crate::share::hidden_char(c) || blank(c)) { '□' } else { c }).collect()
}

fn setup_command(client: &str) -> String {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "trees".into());
    format!("claude mcp add trees-{client} -- \"{exe}\" --agent {client}")
}

/// `trees --agent <client>` (an MCP server) and `trees --do <client> …` (the
/// command line): no window, they talk to the trees that's running.
pub fn from_command_line(args: &[String]) -> Option<i32> {
    let (mode, client) = (args.first()?.as_str(), args.get(1).cloned().unwrap_or_default());
    let remote = agent_surface::remote::Remote::new(&folder(), &client);
    match mode {
        "--agent" => {
            agent_surface::mcp::serve(Arc::new(remote), "trees", env!("CARGO_PKG_VERSION"), std::io::stdin().lock(), std::io::stdout());
            Some(0)
        }
        "--do" => {
            let mut words = args.get(2..).unwrap_or_default().to_vec();
            if !words.first().is_some_and(|w| w == "list-commands" || w == "events") {
                words.insert(0, "do".into());
            } else if words[0] == "list-commands" {
                words[0] = "list".into();
            }
            Some(agent_surface::cli::run(&remote, &words, &mut std::io::stdout()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(command: &str, args: Value, dry_run: bool) -> Call {
        Call { id: 1, client: "t".into(), command: command.into(), args: args.as_object().unwrap().clone(), dry_run }
    }

    fn asks(v: &Verdict) -> bool {
        matches!(v, Verdict::Ask(_))
    }

    #[test]
    fn a_call_doesnt_wait_for_a_computer_thats_off() {
        let on = |list: &[&str]| list.iter().map(PathBuf::from).collect::<Vec<_>>();
        let ask = |d: &Path| {
            let d = d.to_string_lossy().into_owned();
            if d.contains("off") {
                std::thread::sleep(Duration::from_secs(60));
            }
            if d.starts_with("C:") {
                std::thread::sleep(Duration::from_secs(3)); // a disk starting up
            }
            !d.contains("gone")
        };
        let code = |paths: &[PathBuf]| all_answer(paths.iter(), (Duration::from_secs(40), Duration::from_secs(2)), ask).err().map(|r| r.code);
        let t = std::time::Instant::now();
        #[cfg(windows)]
        for (paths, want) in [
            (on(&[r"\\off\share\a", r"\\off\share\b", r"\\off too\share\a"]), Some("not_answering")),
            (on(&[r"\\here\share\a", r"\\off\share\a"]), Some("not_answering")),
            (on(&[r"\\here\share\a", r"\\gone\share\a"]), Some("no_drive")),
            (on(&[r"\\here\share\a", r"C:\a"]), None),
        ] {
            assert_eq!(code(&paths).as_deref(), want, "{paths:?}");
        }
        // Off Windows every path is on "/": this only says that it's asked at all.
        assert_eq!(code(&on(&["/a", "/b"])), None);
        #[cfg(windows)]
        {
            // Both kinds at once: 8 s, not 16.
            let t = std::time::Instant::now();
            let wait = Duration::from_secs(8);
            assert!(all_answer(on(&[r"Q:\a", r"\\off\share\a"]).iter(), (wait, wait), |_| { std::thread::sleep(Duration::from_secs(60)); true }).is_err());
            assert!(t.elapsed() < Duration::from_secs(15), "{:?}", t.elapsed());
            // A drive letter isn't a computer the agent chose.
            assert!(elsewhere(Path::new(r"\\here\share\a")) && elsewhere(Path::new("//here/share")) && !elsewhere(Path::new(r"Y:\a")));
            use crate::shell::{drives, in_this_pc};
            assert!(in_this_pc(Path::new(r"C:\")) && !in_this_pc(Path::new(r"\\here\share\")));
            // Says something on a PC that has network drives.
            assert!(drives().iter().filter(|d| d.share.is_some()).all(|d| !in_this_pc(&d.mount)));
        }
        assert!(t.elapsed() < Duration::from_secs(40), "{:?}", t.elapsed());
        assert_eq!(WAITS, (Duration::from_secs(10), Duration::from_millis(500)));
        // Both before anything else looks at the paths.
        let code = include_str!("agent.rs").replace("\r\n", "\n");
        for (f, end) in [("\nfn judge(", "\n}\n"), ("\n    fn act(", "\n    }\n")] {
            let body = code.split(f).nth(1).unwrap().split(end).next().unwrap();
            let first = ["all_answer(", "lead_away(", "links_answer(", "really(", "holds_system(", "what_goes(", ".is_dir()", "symlink_metadata()"].into_iter().min_by_key(|w| body.find(w).unwrap_or(usize::MAX));
            assert_eq!(first, Some("all_answer("), "{f}");
        }
    }

    #[test]
    fn every_command_says_what_it_does() {
        let s = Surface::builder("trees", "1", "A file explorer.").commands(commands(&panels())).event("folder_opened", "the active tab shows another folder").build();
        assert_eq!(agent_surface::conform::check(s.manifest()), Vec::<String>::new());
        let level = |n: &str| s.manifest().commands.iter().find(|c| c.name == n).unwrap().level;
        for n in ["recycle", "delete_forever"] {
            assert_eq!(level(n), Level::Destructive, "{n}");
        }
        for n in ["sharing", "pairing", "agent_access", "install_update"] {
            assert_eq!(level(n), Level::UserOnly, "{n}");
        }
    }

    #[test]
    #[cfg(windows)]
    fn paths_that_reach_further_are_refused_or_asked_about() {
        for bad in [r"a.txt", r"C:a.txt", r"\a.txt", r"C:\a\..\b", r"\\?\C:\a", r"\\.\PhysicalDrive0", r"C:\a.txt:hidden", "//server/x", ""] {
            assert!(plain(bad).is_none(), "{bad}");
        }
        assert!(plain(r"C:\Videos\a b.mp4").is_some());
        // Another computer: asked about before anything looks at it, and no dry run.
        assert!(asks(&judge(&call("go_to", json!({"folder": r"\\server\share"}), false))));
        assert!(matches!(judge(&call("recycle", json!({"paths": [r"\\server\share\a"]}), true)), Verdict::Refuse(_)));
        for p in [r"C:\Windows\x", r"C:\PROGRA~1\x", r"C:\Users\a\AppData\Roaming\x", r"C:\Users\a\.ssh\x", r"C:\Program Files \x"] {
            assert!(asks(&judge(&call("new_folder", json!({"folder": p}), false))), "{p}");
        }
        assert_eq!(judge(&call("new_folder", json!({"folder": r"C:\zz-trees-test\new"}), false)), Verdict::Allow);
        assert_eq!(judge(&call("go_to", json!({"folder": "This PC"}), false)), Verdict::Allow);
    }

    /// Asked about like a path that names the other computer, and quickly:
    /// nothing went there.
    #[test]
    #[cfg(windows)]
    fn a_link_to_another_computer_is_asked_about_first() {
        let Some(d) = crate::links::tests::links("agent") else { return };
        let p = |n: &str| d.join(n).display().to_string();
        let t = std::time::Instant::now();
        for (c, args) in [
            ("go_to", json!({"folder": p("away")})), ("go_to", json!({"folder": p(r"real\up\x")})), ("open_tab", json!({"folder": p("twice")})),
            ("new_folder", json!({"folder": p(r"away\new")})), ("recycle", json!({"paths": [p(r"away\a")]})), ("copy_to", json!({"paths": [p("real")], "folder": p("away")})),
        ] {
            let Verdict::Ask(Some(why)) = judge(&call(c, args.clone(), false)) else { panic!("{c} {args}") };
            assert!(why.contains("sends your Windows sign-in there"), "{why}");
            assert!(matches!(judge(&call(c, args, true)), Verdict::Refuse(_)));
        }
        assert_eq!(judge(&call("go_to", json!({"folder": p("here")}), false)), Verdict::Allow);
        assert!(fingerprint(&[d.join("here")]) != 0 && fingerprint(&[d.join("here"), d.join("twice")]) == 0);
        // After the yes: one that's off is waited for a little, and only those are asked.
        let asks = |names: &[&str], wait, takes| links_answer(names.iter().map(|n| d.join(n)).collect::<Vec<_>>().iter(), Duration::from_secs(wait), move |p| {
            assert!(!p.ends_with("here"), "on this PC");
            std::thread::sleep(Duration::from_secs(takes));
        });
        assert_eq!(asks(&["here", "away"], 1, 60).unwrap_err().code, "not_answering");
        assert!(asks(&["here", "away"], 30, 0).is_ok() && asks(&["here"], 0, 60).is_ok());
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn opening_files_and_changing_their_kind_asks() {
        let d = std::env::temp_dir();
        let p = |n: &str| d.join(n).display().to_string();
        assert!(asks(&judge(&call("open", json!({"path": p("a.txt")}), false))));
        let base = if cfg!(windows) { r"C:\zz-trees-test\" } else { "/zz-trees-test/" };
        assert!(asks(&judge(&call("rename", json!({"path": format!("{base}a.txt"), "name": "a.exe"}), false))));
        assert_eq!(judge(&call("rename", json!({"path": format!("{base}a.txt"), "name": "b.TXT"}), false)), Verdict::Allow);
    }

    #[test]
    fn a_delete_question_changes_when_the_folder_does() {
        let d = std::env::temp_dir().join(format!("trees-agent-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let ask = || judge(&call("recycle", json!({"paths": [d.display().to_string()]}), false));
        let before = ask();
        std::fs::write(d.join("new.txt"), "x").unwrap();
        assert!(asks(&before) && ask() != before);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    #[cfg(windows)]
    fn new_names_and_whole_homes_ask() {
        let text = |c: &str, args: Value| match judge(&call(c, args, false)) {
            Verdict::Ask(Some(t)) => t,
            v => format!("{v:?}"),
        };
        for (p, n) in [(r"C:\zz-trees-test\bashrc", ".bashrc"), (r"C:\zz-trees-test\x", "Startup"), (r"C:\zz-trees-test\x", " .ssh "), (r"C:\zz-trees-test\x", "WindowsPowerShell")] {
            assert!(text("rename", json!({"path": p, "name": n})).contains("programs use"), "{n}");
        }
        assert!(text("rename", json!({"path": r"C:\zz-trees-test\a.txt", "name": "a.exe "})).contains("what kind"));
        let home = std::env::var("USERPROFILE").unwrap();
        for p in [home.as_str(), &home.to_uppercase(), &format!(r"{home}\"), r"C:\Users", r"C:\"] {
            for c in ["move_to", "copy_to"] {
                assert!(text(c, json!({"paths": [p], "folder": r"C:\zz-trees-test"})).contains("folders in it"), "{c} {p}");
            }
        }
        assert_eq!(judge(&call("copy_to", json!({"paths": [r"C:\zz-trees-test\a"], "folder": r"C:\zz-trees-test\b"}), false)), Verdict::Allow);
        // Every reason is given for other computers too.
        let far = text("rename", json!({"path": r"\\server\s\a.txt", "name": "a.exe"}));
        assert!(far.contains("another computer") && far.contains("what kind"), "{far}");
        assert!(text("delete_forever", json!({"paths": [r"\\server\s\a", r"\\server\s\b"]})).contains("2 items"));
    }

    #[test]
    fn nothing_changes_under_a_question_or_a_running_delete() {
        let at = |id: u64, command: &str, dry: bool| Call { id, ..call(command, json!({}), dry) };
        let code = |r: Option<Refusal>| r.map(|r| r.code.to_string());
        let ask = [at(5, "delete_forever", false)];
        for c in ["rename", "move_to", "copy_to", "new_folder", "recycle", "delete_forever", "open", "picture_save_copy"] {
            assert_eq!(code(must_wait(&at(6, c, false), &ask, false, false)).as_deref(), Some("question_open"), "{c}");
            // The yes is given, and the delete is still working its way down.
            assert_eq!(code(must_wait(&at(6, c, false), &[], true, true)).as_deref(), Some("busy"), "{c}");
        }
        // The call being asked about, looking, and dry runs go on.
        assert_eq!(code(must_wait(&at(5, "delete_forever", false), &ask, false, false)), None);
        assert_eq!(code(must_wait(&at(6, "list", false), &ask, true, true)), None);
        assert_eq!(code(must_wait(&at(6, "recycle", true), &ask, true, true)), None);
        // The person's own copy only holds up deletes.
        assert_eq!(code(must_wait(&at(6, "rename", false), &[], false, true)), None);
        assert_eq!(code(must_wait(&at(6, "recycle", false), &[], false, true)).as_deref(), Some("busy"));
    }

    #[test]
    fn this_pc_is_never_a_place_to_put_files() {
        let base = if cfg!(windows) { r"C:\zz-trees-test\" } else { "/zz-trees-test/" };
        for c in ["copy_to", "move_to", "new_folder", "open_tab"] {
            let v = judge(&call(c, json!({"paths": [format!("{base}a"), format!("{base}b")], "folder": "This PC"}), false));
            assert!(matches!(v, Verdict::Refuse(_)), "{c}: {v:?}");
        }
        let (from, to) = call_paths(&call("move_to", json!({"paths": [format!("{base}a")], "folder": format!("{base}b")}), false)).unwrap();
        assert_eq!((from, to), (vec![PathBuf::from(format!("{base}a"))], Some(PathBuf::from(format!("{base}b")))));
    }

    #[test]
    fn a_swapped_file_or_a_combined_folder_shows() {
        let d = std::env::temp_dir().join(format!("trees-agent-swap-{}", std::process::id()));
        std::fs::create_dir_all(d.join("in/x")).unwrap();
        std::fs::create_dir_all(d.join("out/x")).unwrap();
        let (junk, thesis) = (d.join("in/x/junk.txt"), d.join("in/x/thesis.txt"));
        std::fs::write(&junk, "junk").unwrap();
        std::fs::write(&thesis, "years of work").unwrap();
        let (file, folder) = ([junk.clone()], [d.join("in")]);
        let mut seen = Seen::new();
        let mut ask = |p: &[PathBuf], id| note_changes(&mut seen, id, fingerprint(p), "1 item.".into());
        let first = (ask(&file, 1), ask(&folder, 2));
        for _ in 0..20 {
            assert_eq!(first, (ask(&file, 1), ask(&folder, 2)), "nothing changed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::fs::rename(&junk, d.join("in/x/old.txt")).unwrap();
        std::fs::rename(&thesis, &junk).unwrap();
        let then = (ask(&file, 1), ask(&folder, 2));
        assert!(then.0 != first.0 && then.1 != first.1, "{then:?}");
        assert_eq!(then.0, ask(&file, 1), "asked once more, not forever");
        // However much else is asked in between, the change isn't forgotten.
        (10..1000).for_each(|id| drop(ask(&[], id)));
        assert_eq!(then.0, ask(&file, 1));
        // An empty folder in the place of another empty one.
        std::fs::create_dir_all(d.join("e/box")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::create_dir_all(d.join("other")).unwrap();
        let before = fingerprint(&[d.join("e")]);
        std::fs::rename(d.join("e/box"), d.join("gone")).unwrap();
        std::fs::rename(d.join("other"), d.join("e/box")).unwrap();
        assert_ne!(before, fingerprint(&[d.join("e")]));
        let v = judge(&call("copy_to", json!({"paths": [d.join("in/x").display().to_string()], "folder": d.join("out").display().to_string()}), false));
        assert!(matches!(&v, Verdict::Ask(Some(t)) if t.contains("combined")), "{v:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Draws the question with these events, and says where each text is.
    fn frame(ctx: &egui::Context, ask: &agent_surface::Ask, ready: bool, events: Vec<egui::Event>) -> (Option<bool>, Vec<(String, egui::Pos2)>) {
        let mut answer = None;
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(900.0, 700.0))), events, ..Default::default() };
        let out = ctx.run(input, |ctx| answer = question(ctx, &Theme::named("", true), ask, ready));
        let texts = out.shapes.iter().filter_map(|s| match &s.shape {
            egui::Shape::Text(t) => Some((t.galley.text().to_string(), t.visual_bounding_rect().center())),
            _ => None,
        });
        (answer, texts.collect())
    }

    #[test]
    fn the_question_shows_everything_and_only_a_real_click_allows_it() {
        struct Nothing;
        impl Host for Nothing {
            fn state(&mut self) -> Value {
                Value::Null
            }
            fn run(&mut self, _: &Call) -> Result<Ran, Refusal> {
                unreachable!()
            }
        }
        let s = Surface::builder("trees", "1", "A file explorer.").commands(commands(&panels())).build();
        let client = agent_surface::Client { name: "tester".into(), level: Level::Destructive };
        let args = json!({"paths": ["C:\\a\\one.txt", "C:\\a\\two\u{202e}txt.exe"]});
        s.submit(&client, "recycle", args.as_object().unwrap().clone(), false).unwrap();
        s.poll(&mut Nothing);
        let ask = s.asks().remove(0);
        let ctx = egui::Context::default();
        // The first frames only measure.
        for _ in 0..3 {
            frame(&ctx, &ask, true, vec![]);
        }
        let (_, texts) = frame(&ctx, &ask, true, vec![]);
        let at = |t: &str| texts.iter().find(|x| x.0.contains(t)).unwrap_or_else(|| panic!("{t} isn't shown: {texts:?}")).1;
        for t in ["tester asks", "Recycle Bin", "one.txt", "two□txt.exe"] {
            at(t);
        }
        let click = |ready: bool, p: egui::Pos2| {
            let button = |pressed| egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
            frame(&ctx, &ask, ready, vec![egui::Event::PointerMoved(p)]);
            let a = frame(&ctx, &ask, ready, vec![button(true)]).0;
            a.or(frame(&ctx, &ask, ready, vec![button(false)]).0)
        };
        assert_eq!(click(false, at("Allow this once")), None, "too soon after it came up");
        assert_eq!(click(true, at("Allow this once")), Some(true));
        assert_eq!(click(true, at("Don't allow")), Some(false));
        let key = |key| vec![egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() }];
        assert_eq!(frame(&ctx, &ask, true, key(Key::Enter)).0, None, "Enter was meant for something else");
        assert_eq!(frame(&ctx, &ask, true, key(Key::Escape)).0, Some(false));
    }

    #[test]
    fn names_cant_hide_characters() {
        assert_eq!(visible_text("a\u{202e}gpj.exe\u{200b}"), "a□gpj.exe□");
        assert_eq!(visible_text("a\u{3164}\u{e0041}\u{ad}\u{61c}b\nc"), "a□□□□b\nc");
    }

    #[test]
    fn panels_drop_where_they_are_let_go() {
        assert_eq!(side_at(10.0, 0.0, 1000.0), ("left", 0));
        assert_eq!(side_at(300.0, 0.0, 1000.0).0, "left");
        assert_eq!(side_at(700.0, 0.0, 1000.0), ("right", 0));
        assert_eq!(side_at(990.0, 0.0, 1000.0), ("right", usize::MAX));
    }
}
