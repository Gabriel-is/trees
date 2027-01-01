//! "Get space back": cleanup suggestions from a scan, biggest first.
//! The same ideas as the Glass Widget's reclaim plan, made general.

use std::path::PathBuf;

use super::categories::TEMPORARY;
use super::scan::{Analysis, Dupe, REENCODE_SAVE};

/// Copies worth suggesting: not program files (apps ship their own copies of
/// the same DLLs, and removing one breaks that app) or system files.
pub fn worth_deduping(d: &Dupe) -> bool {
    let ext = d.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    if matches!(ext.as_str(), "dll" | "exe" | "sys" | "so" | "dylib" | "pak" | "dat" | "bin" | "node" | "msi" | "cab" | "winmd" | "pdb") {
        return false;
    }
    !d.paths.iter().any(|p| {
        let s = p.to_string_lossy().to_ascii_lowercase().replace('\\', "/");
        ["/windows/", "/program files", "/programdata/", "/appdata/local/microsoft/", "/$recycle.bin/", "/usr/", "/opt/", "/.cache/", "/node_modules/", "/steamapps/common/"]
            .iter()
            .any(|x| s.contains(x))
    })
}

#[derive(Clone, Debug)]
pub struct Tip {
    pub id: &'static str,
    pub title: String,
    pub bytes: u64,
    /// The size is a guess (re-encodes).
    pub estimate: bool,
    pub detail: String,
    pub how: String,
    /// Items to review: (path, bytes, note). Paths can be recycled from the list.
    pub items: Vec<(PathBuf, u64, String)>,
    /// The items are safe to recycle as a group (rebuildable junk).
    pub bulk_ok: bool,
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

pub fn plan(a: &Analysis, recycle_bin: Option<(u64, usize)>) -> Vec<Tip> {
    let mut tips = Vec::new();
    let of_kind = |k: &str| a.junk.iter().filter(|j| j.kind == k && j.reason != "Recycle Bin").collect::<Vec<_>>();

    let build = of_kind("build");
    if !build.is_empty() {
        tips.push(Tip {
            id: "build",
            title: "Build junk in code projects".into(),
            bytes: build.iter().map(|j| j.bytes).sum(),
            estimate: false,
            detail: format!("{} such as node_modules, target, .venv and framework caches. They rebuild on the next install or build.", plural(build.len() as u64, "folder", "folders")),
            how: "Safe to recycle for any project you're not working on right now. npm install or cargo build brings them back.".into(),
            items: build.iter().map(|j| (j.path.clone(), j.bytes, j.reason.to_string())).collect(),
            bulk_ok: true,
        });
    }

    let (temp, cache): (Vec<_>, Vec<_>) = of_kind("cache").into_iter().partition(|j| j.reason == TEMPORARY);
    if !cache.is_empty() {
        tips.push(Tip {
            id: "cache",
            title: "App caches".into(),
            bytes: cache.iter().map(|j| j.bytes).sum(),
            estimate: false,
            detail: format!("{} that browsers, graphics drivers and other apps fill to start faster.", plural(cache.len() as u64, "folder", "folders")),
            how: "Safe to clear at any time: apps build them again, so the space slowly comes back. Files in use stay; close the app to clear those too.".into(),
            items: cache.iter().map(|j| (j.path.clone(), j.bytes, j.reason.to_string())).collect(),
            bulk_ok: false,
        });
    }

    if !temp.is_empty() {
        tips.push(Tip {
            id: "temp",
            title: "Temporary files".into(),
            bytes: temp.iter().map(|j| j.bytes).sum(),
            estimate: false,
            detail: format!("{} where programs keep what they're working on. That can be a running installer, an unfinished download or unsaved work.", plural(temp.len() as u64, "folder", "folders")),
            how: "Close your programs and let installers finish first. These files don't come back by themselves.".into(),
            items: temp.iter().map(|j| (j.path.clone(), j.bytes, j.reason.to_string())).collect(),
            bulk_ok: false,
        });
    }

    let marked = of_kind("marked");
    if !marked.is_empty() {
        tips.push(Tip {
            id: "marked",
            title: "Folders already marked as junk".into(),
            bytes: marked.iter().map(|j| j.bytes).sum(),
            estimate: false,
            detail: format!("{} named like \"_junk\", \"_quarantine\" or \"_reencode originals\".", plural(marked.len() as u64, "folder", "folders")),
            how: "Look them over, then recycle.".into(),
            items: marked.iter().map(|j| (j.path.clone(), j.bytes, j.reason.to_string())).collect(),
            bulk_ok: false,
        });
    }

    let dupes: Vec<&Dupe> = a.dupes.iter().filter(|d| worth_deduping(d)).collect();
    let dupe_bytes: u64 = dupes.iter().map(|d| d.size * (d.paths.len() as u64 - 1)).sum();
    if dupe_bytes > 0 {
        let mut items = Vec::new();
        for d in &dupes {
            for p in &d.paths {
                items.push((p.clone(), d.size, format!("{} copies", d.paths.len())));
            }
        }
        tips.push(Tip {
            id: "dupes",
            title: "Likely duplicates".into(),
            bytes: dupe_bytes,
            estimate: false,
            detail: format!("{} that exist more than once with the same name and size.", plural(dupes.len() as u64, "big file", "big files")),
            how: "Hover a copy to preview it, keep the one in the right place, recycle the others.".into(),
            items,
            bulk_ok: false,
        });
    }

    if a.downloads_old.1 > 0 {
        tips.push(Tip {
            id: "downloads",
            title: "Old installers and archives in Downloads".into(),
            bytes: a.downloads_old.1,
            estimate: false,
            detail: format!("{} (setup files, zips, ISOs) older than 30 days.", plural(a.downloads_old.0, "file", "files")),
            how: "Installers you already ran are safe to recycle.".into(),
            items: a.downloads_top.iter().map(|(b, p)| (p.clone(), *b, String::new())).collect(),
            bulk_ok: false,
        });
    }

    if a.reencode.1 > 0 {
        tips.push(Tip {
            id: "reencode",
            title: "Big videos not yet in HEVC".into(),
            bytes: (a.reencode.1 as f64 * REENCODE_SAVE) as u64,
            estimate: true,
            detail: format!(
                "{} that look like H.264 by their names ({} in all). Re-encoding gives back roughly {}%.",
                plural(a.reencode.0, "video", "videos"),
                crate::entries::human_size(a.reencode.1),
                (REENCODE_SAVE * 100.0) as u32
            ),
            how: "Re-encode the ones worth keeping to HEVC (HandBrake or ffmpeg), check them, then recycle the originals. Skip low-bitrate files.".into(),
            items: a.reencode_dirs.iter().map(|(p, n, b)| (p.clone(), *b, plural(*n, "video", "videos"))).collect(),
            bulk_ok: false,
        });
    }

    if let Some((bytes, n)) = recycle_bin.filter(|r| r.0 > 0) {
        tips.push(Tip {
            id: "recycle",
            title: "Recycle Bin".into(),
            bytes,
            estimate: false,
            detail: format!("{} already deleted, still taking space.", plural(n as u64, "item", "items")),
            how: "Empty it when you're sure you won't need anything back.".into(),
            items: Vec::new(),
            bulk_ok: false,
        });
    }

    tips.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    tips
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::scan::Junk;

    #[test]
    fn program_files_copies_are_not_suggested() {
        let d = |name: &str, paths: &[&str]| Dupe { name: name.into(), size: 1, paths: paths.iter().map(|p| p.into()).collect() };
        assert!(!worth_deduping(&d("msedge.dll", &["C:\\Program Files\\A\\msedge.dll", "C:\\Program Files (x86)\\B\\msedge.dll"])));
        assert!(!worth_deduping(&d("big.mkv", &["C:\\Windows\\x\\big.mkv", "D:\\big.mkv"])));
        assert!(worth_deduping(&d("big.mkv", &["C:\\Users\\g\\Videos\\big.mkv", "D:\\Backup\\big.mkv"])));
    }

    #[test]
    fn plan_sorts_and_counts() {
        let mut a = Analysis::default();
        a.junk.push(Junk { path: "p/node_modules".into(), kind: "build".into(), reason: "npm".into(), bytes: 500, files: 9 });
        a.junk.push(Junk { path: "p/_junk".into(), kind: "marked".into(), reason: "marked".into(), bytes: 50, files: 1 });
        a.dupes.push(Dupe { name: "a.mkv".into(), size: 1000, paths: vec!["x/a.mkv".into(), "y/a.mkv".into(), "z/a.mkv".into()] });
        a.reencode = (2, 10_000);
        let t = plan(&a, Some((70, 3)));
        let ids: Vec<_> = t.iter().map(|t| t.id).collect();
        assert_eq!(ids, ["reencode", "dupes", "build", "recycle", "marked"]);
        assert_eq!(t[1].bytes, 2000, "two of three copies come back");
        assert_eq!(t[1].items.len(), 3);
        assert!(t[0].estimate && t[0].bytes == 4500);
        assert!(t[2].bulk_ok);
    }

    #[test]
    fn temporary_files_are_not_called_a_cache() {
        let mut a = Analysis::default();
        for (p, bytes) in [(r"c:\users\x\appdata\local\nvidia\dxcache", 500), (r"c:\users\x\appdata\local\temp", 90)] {
            let name = p.rsplit('\\').next().unwrap();
            let reason = super::super::categories::cache_dir(p, name).unwrap();
            a.junk.push(Junk { path: p.into(), kind: "cache".into(), reason: reason.into(), bytes, files: 1 });
        }
        let t = plan(&a, None);
        assert_eq!(t.iter().map(|t| (t.id, t.bytes, t.items.len())).collect::<Vec<_>>(), [("cache", 500, 1), ("temp", 90, 1)]);
    }

    #[test]
    fn empty_scan_has_no_tips() {
        assert!(plan(&Analysis::default(), Some((0, 0))).is_empty());
    }
}
