//! trees: a file explorer with Scrub-style video previews (hover to play,
//! Shift+wheel to skim, Shift+right-click for info) and an Apple-like view
//! of what's using your disk space.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// Some helpers (mpv events, drive flags, scan fields) are kept for features
// that are planned but not wired up yet.
#![allow(dead_code)]

mod agentcopy;
mod app;
mod browser;
mod camera;
mod claude;
mod clickguard;
mod cloud;
mod columns;
mod compress;
mod crashlog;
mod ctxmenu;
mod dircache;
mod eggs;
mod entries;
mod faces;
mod feedback;
mod fileops;
mod folderinfo;
mod foldertotal;
mod gl_procs;
mod icons;
mod labels;
mod layers;
mod mcp;
mod mpv;
#[cfg(test)]
mod perfbench;
mod picture;
mod preview;
mod query;
mod saver;
mod search;
mod settings;
mod share;
mod shelf;
mod shell;
mod space;
mod surface;
mod tab;
mod tabstrip;
mod textfit;
mod treemap;
mod tsniff;
mod update;
mod theme;
mod thumbs;
mod tone;

use std::path::PathBuf;

// Tests count heap bytes (src/perfbench.rs); the app uses the system allocator.
#[cfg(test)]
#[global_allocator]
static ALLOC: perfbench::Counting = perfbench::Counting;

fn main() -> eframe::Result<()> {
    // The updater's helper (a temp copy of trees.exe): install, then exit.
    if update::helper_main() {
        return Ok(());
    }
    // `trees --mcp`: no window, an MCP server on stdin/stdout for Claude (mcp.rs).
    if std::env::args().any(|a| a == "--mcp") {
        mcp::serve();
        return Ok(());
    }
    // `trees --agent <client>` and `--do <client> <command>`: app/agent.rs.
    let words: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    if let Some(code) = app::agent::from_command_line(&words) {
        std::process::exit(code);
    }
    // crash.log in the config folder: panics and UI stalls (BUGS-wed #8).
    crashlog::install(&settings::config_dir());
    // `trees <folder>` opens that folder; a file opens its folder with it selected.
    // Real case, absolute, and without the `\\?\` prefix canonicalize adds on
    // Windows (it used to show in the address bar).
    // An empty argument (`trees ""`) is no argument: the saved tabs open.
    let start = std::env::args_os().nth(1).filter(|a| !a.is_empty()).map(start_path).map(|p| {
        let real = dircache::ask_all(std::slice::from_ref(&p), dircache::WAIT, labels::real_path).pop();
        real.flatten().flatten().unwrap_or(p)
    });
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/trees.png")).ok();
    let mut viewport = eframe::egui::ViewportBuilder::default().with_title("trees").with_inner_size([1320.0, 840.0]).with_min_inner_size([720.0, 420.0]).with_drag_and_drop(true);
    // TREES_WINDOW_AT=x,y: open there without taking the focus (test runs
    // while someone is using the PC).
    if let Some((x, y)) = std::env::var("TREES_WINDOW_AT").ok().and_then(|v| v.split_once(',').and_then(|(x, y)| Some((x.trim().parse::<f32>().ok()?, y.trim().parse::<f32>().ok()?)))) {
        viewport = viewport.with_position([x, y]).with_active(false);
    }
    if let Some(i) = icon {
        viewport = viewport.with_icon(i);
    }
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        // No GL vsync on Windows: with it, NVIDIA shows clear-only (blank)
        // frames when a video frame is drawn while other textures upload
        // (thumbnails), which reads as flicker. scrub hit the same wall; frames
        // are paced to the display by `surface::pace` instead. TREES_VSYNC=1
        // restores GL vsync.
        vsync: std::env::var_os("TREES_VSYNC").is_some() || !cfg!(windows),
        ..Default::default()
    };
    eframe::run_native("trees", options, Box::new(move |cc| Ok(Box::new(app::App::new(cc, start)))))
}

/// The folder given at the start. `trees "F:\"` arrives as `F:"`, because the
/// backslash belongs to the quote then, and `F:` alone is not the drive's top
/// folder but wherever it was used last.
fn start_path(arg: std::ffi::OsString) -> PathBuf {
    if cfg!(windows) {
        let s = arg.to_string_lossy();
        let t = s.trim_end_matches('"');
        if t.len() == 2 && t.ends_with(':') {
            return PathBuf::from(format!("{t}\\"));
        }
        if t.len() < s.len() {
            return PathBuf::from(t);
        }
    }
    PathBuf::from(arg)
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn a_drive_given_at_the_start_is_its_top_folder() {
        for (arg, want) in [("F:\"", r"F:\"), ("F:", r"F:\"), (r"F:\", r"F:\"), ("F:\\a b\"", r"F:\a b"), (r"F:\a", r"F:\a")] {
            assert_eq!(super::start_path(arg.into()).as_os_str(), want, "{arg}");
        }
    }
}
