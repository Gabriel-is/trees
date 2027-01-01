//! Storage categories, junk folders and media heuristics, ported from the
//! Glass Widget's storage dashboard (`storage_core.rs`, same author).
//!
//! Paths are compared lower-cased with backslashes, e.g. `d:\media\tv\show\s01e02.mkv`.
//! On Linux, `norm` turns `/home/x/Videos/a.mkv` into `\home\x\videos\a.mkv`
//! so the same rules apply.

/// Every category the dashboard knows about, in display order.
/// (id, label, reclaimable-if-needed)
pub const CATEGORIES: &[(&str, &str, bool)] = &[
    ("movies", "Movies", true),
    ("tv", "TV shows", true),
    ("private", "Private", true),
    ("video", "Other video", true),
    ("games", "Games", true),
    ("code", "Code projects", false),
    ("buildjunk", "Build junk", true),
    ("photos", "Photos", false),
    ("music", "Music & audio", false),
    ("docs", "Documents", false),
    ("archives", "Installers & archives", true),
    ("apps", "Apps & caches", false),
    ("junk", "Marked junk & recycle bin", true),
    ("other", "Other", false),
    ("system", "Windows & unscanned", false),
];

pub const VIDEO_EXT: &[&str] = &["mkv", "mp4", "avi", "mov", "wmv", "m4v", "ts", "mts", "m2ts", "webm", "flv", "mpg", "mpeg", "vob", "3gp"];
const PHOTO_EXT: &[&str] = &["jpg", "jpeg", "png", "heic", "heif", "gif", "webp", "tif", "tiff", "bmp", "raw", "cr2", "cr3", "nef", "arw", "dng", "psd"];
const MUSIC_EXT: &[&str] = &["mp3", "flac", "wav", "m4a", "aac", "ogg", "opus", "aiff", "aif", "wma", "alac", "als", "logicx", "mid", "midi"];
const DOC_EXT: &[&str] = &["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "rtf", "odt", "pages", "numbers", "key", "epub", "csv"];
const ARCHIVE_EXT: &[&str] = &["zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz", "iso", "img", "dmg", "exe", "msi", "msix", "appx", "pkg", "bin", "cab"];

/// Folder names that hold rebuildable output. Returns a short reason.
/// `target` only counts when the parent folder has a Cargo.toml (the caller checks).
pub fn build_junk_dir(name_lower: &str) -> Option<&'static str> {
    Some(match name_lower {
        "node_modules" => "npm packages (reinstall with npm install)",
        ".venv" | "venv" => "Python virtualenv (recreate with pip)",
        "__pycache__" => "Python bytecode cache",
        ".next" | ".nuxt" | ".svelte-kit" | ".turbo" | ".parcel-cache" | ".vite" => "framework build cache",
        ".gradle" => "Gradle cache",
        _ => return None,
    })
}

/// Folders already marked as safe to delete (by you or a cleanup script).
pub fn marked_junk_dir(name_lower: &str) -> Option<&'static str> {
    if name_lower.starts_with("_junk") {
        return Some("marked “delete me”");
    }
    Some(match name_lower {
        "_reencode originals" => "originals kept after a re-encode",
        "_quarantine" => "quarantined suspicious files",
        "$recycle.bin" => "Recycle Bin",
        _ => return None,
    })
}

/// Windows folders that are skipped entirely (counted as "Windows & unscanned").
pub fn skip_dir(path_lower: &str) -> bool {
    let p = path_lower.trim_end_matches('\\');
    // only at a drive root: x:\windows, x:\system volume information, x:\recovery …
    // `get(3..)`, not `[3..]`: byte 3 can sit inside a char ("c:é…").
    if let (true, Some(top)) = (p.as_bytes().get(1) == Some(&b':'), p.get(3..).filter(|t| !t.is_empty())) {
        if top.contains('\\') {
            return false;
        }
        return matches!(top, "windows" | "system volume information" | "recovery" | "$windows.~bt" | "$windows.~ws" | "$winreagent" | "config.msi" | "$sysreset" | "windows.old");
    }
    false
}

/// Lower-case a path and use backslashes, the form every rule here expects.
pub fn norm(path: &str) -> String {
    path.to_lowercase().replace('/', "\\")
}

/// Why a temp folder is on the list. Unlike a cache it may hold work in progress.
pub const TEMPORARY: &str = "temporary files";

/// Cache folders: rebuilt by the app that made them.
pub fn cache_dir(path_lower: &str, name_lower: &str) -> Option<&'static str> {
    let in_app_data = path_lower.contains("\\appdata\\") || path_lower.contains("\\.cache\\") || path_lower.contains("\\library\\caches\\");
    match name_lower {
        "cache" | "cache2" | "code cache" | "gpucache" | "shadercache" | "dxcache" | "grshadercache" | "cache_data" if in_app_data => {
            Some("app cache (rebuilt automatically)")
        }
        "temp" | "tmp" if path_lower.contains("\\appdata\\local\\") => Some(TEMPORARY),
        ".cache" if !in_app_data => Some("cache folder (rebuilt automatically)"),
        _ => None,
    }
}

pub fn ext_of(name_lower: &str) -> &str {
    match name_lower.rfind('.') {
        Some(i) if i + 1 < name_lower.len() => &name_lower[i + 1..],
        _ => "",
    }
}

pub fn is_video(ext: &str) -> bool {
    VIDEO_EXT.contains(&ext)
}

/// Looks like a TV episode: S01E02, 1x02, "season 3".
pub fn looks_tv(path_lower: &str) -> bool {
    if path_lower.contains("\\tv\\") || path_lower.contains("\\tv shows\\") || path_lower.contains("\\season ") {
        return true;
    }
    let b = path_lower.as_bytes();
    for i in 0..b.len().saturating_sub(5) {
        if b[i] == b's' && b[i + 1].is_ascii_digit() && b[i + 2].is_ascii_digit() && b[i + 3] == b'e' && b[i + 4].is_ascii_digit() {
            let before_ok = i == 0 || !b[i - 1].is_ascii_alphabetic();
            if before_ok {
                return true;
            }
        }
    }
    false
}

const GAME_MARKERS: &[&str] = &[
    "\\steamapps\\", "\\steamlibrary\\", "\\epic games\\", "\\gog games\\", "\\gog galaxy\\games\\", "\\xboxgames\\",
    "\\ea games\\", "\\origin games\\", "\\ubisoft game launcher\\games\\", "\\riot games\\", "\\battle.net\\",
    "\\games\\", "\\emulation\\", "\\roms\\",
];

/// A user rule from config: if `contains` (lower-case) appears in the path, use `category`.
pub struct Rule {
    pub contains: String,
    pub category: String,
}

/// Classify one file. `in_repo` is true inside any folder tree that has a `.git`.
/// `ts_code`: a `.ts` / `.mts` that's TypeScript, not video (see `tsniff.rs`).
pub fn classify<'a>(path_lower: &str, name_lower: &str, ts_code: bool, games_drive: Option<char>, in_repo: bool, rules: &'a [Rule]) -> &'a str
where
    'static: 'a,
{
    let ext = ext_of(name_lower);
    for r in rules {
        if !r.contains.is_empty() && path_lower.contains(r.contains.as_str()) {
            return r.category.as_str();
        }
    }
    let drive = path_lower.chars().next().unwrap_or(' ');
    if Some(drive) == games_drive || GAME_MARKERS.iter().any(|m| path_lower.contains(m)) {
        return "games";
    }
    if in_repo {
        return "code";
    }
    if is_video(ext) && !ts_code {
        if looks_tv(path_lower) {
            return "tv";
        }
        if path_lower.contains("\\movies\\") || path_lower.contains("\\films\\") {
            return "movies";
        }
        return "video";
    }
    // root files: pagefile.sys, hiberfil.sys, swapfile.sys
    if path_lower.as_bytes().get(1) == Some(&b':') && path_lower.get(3..).is_some_and(|r| !r.contains('\\')) && ext == "sys" {
        return "system";
    }
    if path_lower.contains("\\program files") || path_lower.contains("\\programdata\\") || path_lower.contains("\\appdata\\") {
        return "apps";
    }
    if path_lower.contains("\\code\\") || path_lower.contains("\\repos\\") || path_lower.contains("\\projects\\") {
        return "code";
    }
    if PHOTO_EXT.contains(&ext) {
        return "photos";
    }
    if MUSIC_EXT.contains(&ext) {
        return "music";
    }
    if DOC_EXT.contains(&ext) {
        return "docs";
    }
    if ARCHIVE_EXT.contains(&ext) || ext == "vhdx" || ext == "vmdk" {
        return "archives";
    }
    "other"
}

/// Already HEVC/AV1, 4K or HDR by its name: re-encoding won't help these.
pub fn name_says_efficient(name_lower: &str) -> bool {
    ["x265", "h265", "h.265", "hevc", "av1", "2160p", "4k", "hdr", "dv", "dolby vision", "uhd"]
        .iter()
        .any(|t| {
            if *t == "dv" || *t == "4k" {
                // only as a separate token
                name_lower
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|w| w == *t)
            } else {
                name_lower.contains(t)
            }
        })
}

/// Unix seconds → (year, month) in UTC. Howard Hinnant's civil-from-days.
pub fn year_month(secs: i64) -> (i32, u32) {
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (yoe + era * 400 + if m <= 2 { 1 } else { 0 }) as i32;
    (y, m)
}

pub fn month_key(secs: i64) -> String {
    let (y, m) = year_month(secs);
    format!("{y:04}-{m:02}")
}

/// Top-level (`x:\a`) and second-level (`x:\a\b`) folder keys for a file path.
pub fn folder_keys(path: &str) -> (Option<String>, Option<String>) {
    // keep original case for display
    let parts: Vec<&str> = path.split('\\').collect();
    // parts[0] = "X:", last = file name
    if parts.len() < 3 {
        return (None, None);
    }
    let d1 = format!("{}\\{}", parts[0], parts[1]);
    let d2 = if parts.len() >= 4 { Some(format!("{}\\{}\\{}", parts[0], parts[1], parts[2])) } else { None };
    (Some(d1), d2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(p: &str) -> String {
        let pl = p.to_lowercase();
        let name = pl.rsplit('\\').next().unwrap().to_string();
        classify(&pl, &name, false, Some('s'), false, &[]).to_string()
    }

    #[test]
    fn classifies_media_libraries() {
        assert_eq!(c(r"D:\Movies\Dream Scenario (2023) [1080p] [HEVC].mkv"), "movies");
        assert_eq!(c(r"D:\Media\Movies\Heat (1995).mkv"), "movies");
        assert_eq!(c(r"D:\Media\TV\Severance (2022)\Season 01\Severance (2022) - S01E01.mkv"), "tv");
        assert_eq!(c(r"D:\Media\Some.Show.S02E05.1080p.mkv"), "tv");
        assert_eq!(c(r"C:\Users\x\Videos\birthday.mp4"), "video");
    }

    #[test]
    fn classifies_games_apps_and_files() {
        assert_eq!(c(r"S:\Elden Ring\game.exe"), "games");
        assert_eq!(c(r"C:\Program Files (x86)\Steam\steamapps\common\Hades\x.pak"), "games");
        assert_eq!(c(r"D:\Games\Some Game\setup-1.bin"), "games");
        assert_eq!(c(r"C:\Program Files\App\app.dll"), "apps");
        assert_eq!(c(r"C:\Users\x\AppData\Local\Temp\a.tmp"), "apps");
        assert_eq!(c(r"C:\pagefile.sys"), "system");
        assert_eq!(c(r"C:\Users\x\Downloads\setup.exe"), "archives");
        assert_eq!(c(r"C:\Users\x\Pictures\IMG_0001.HEIC"), "photos");
        assert_eq!(c(r"C:\Users\x\Music\song.flac"), "music");
        assert_eq!(c(r"C:\Users\x\Documents\taxes.pdf"), "docs");
        assert_eq!(c(r"C:\Users\x\Documents\code\scrub\src\main.rs"), "code");
        assert_eq!(c(r"C:\Users\x\weird.xyz"), "other");
    }

    #[test]
    fn typescript_is_not_video() {
        let c = |p: &str, code: bool| classify(p, p.rsplit('\\').next().unwrap(), code, None, false, &[]).to_string();
        assert_eq!(c(r"d:\rec\news.ts", false), "video");
        assert_eq!(c(r"d:\cam\clip.mts", false), "video");
        assert_eq!(c(r"d:\stuff\app.ts", true), "other", "like a loose .js");
        assert_eq!(c(r"d:\projects\x\app.ts", true), "code");
        assert_eq!(c(r"c:\program files\app\main.ts", true), "apps");
    }

    #[test]
    fn private_folder_via_rule() {
        let rules = vec![Rule { contains: "\\private\\".into(), category: "private".into() }];
        let pl = r"e:\private\clip.mp4";
        assert_eq!(classify(pl, "clip.mp4", false, None, false, &rules), "private");
    }

    #[test]
    fn repo_and_rules_win() {
        let pl = r"f:\work\thing\video.mp4";
        assert_eq!(classify(pl, "video.mp4", false, None, true, &[]), "code");
        let rules = vec![Rule { contains: "\\work\\".into(), category: "docs".into() }];
        assert_eq!(classify(pl, "video.mp4", false, None, true, &rules), "docs");
    }

    #[test]
    fn junk_dirs() {
        assert!(build_junk_dir("node_modules").is_some());
        assert!(build_junk_dir("src").is_none());
        assert!(marked_junk_dir("_junk (delete me)").is_some());
        assert!(marked_junk_dir("_reencode originals").is_some());
        assert!(marked_junk_dir("$recycle.bin").is_some());
        assert!(skip_dir(r"c:\windows"));
        assert!(skip_dir(r"c:\system volume information\"));
        assert!(!skip_dir(r"c:\users\x\windows"));
        assert!(!skip_dir(r"c:\users"));
    }

    #[test]
    fn caches_and_linux_paths() {
        assert!(cache_dir(r"c:\users\x\appdata\local\google\chrome\user data\default\cache", "cache").is_some());
        assert!(cache_dir(r"c:\users\x\appdata\local\temp", "temp").is_some());
        assert!(cache_dir(r"\home\x\.cache", ".cache").is_some());
        assert!(cache_dir(r"d:\projects\cache", "cache").is_none());
        assert_eq!(norm("/home/X/Videos/A.mkv"), r"\home\x\videos\a.mkv");
        // Linux paths classify like Windows ones (and don't panic on non-ASCII).
        let pl = norm("/home/x/Movies/Héat (1995).mkv");
        assert_eq!(classify(&pl, "héat (1995).mkv", false, None, false, &[]), "movies");
        assert_eq!(classify(&norm("/é/pagefile.sys"), "pagefile.sys", false, None, false, &[]), "other");
    }

    #[test]
    fn efficient_names() {
        assert!(name_says_efficient("movie (2021) [1080p] [hevc].mkv"));
        assert!(name_says_efficient("the matrix 2160p hdr.mkv"));
        assert!(name_says_efficient("show s01e01 4k.mkv"));
        assert!(!name_says_efficient("heat (1995) [1080p].mkv"));
        assert!(!name_says_efficient("dvd rip.avi")); // "dv" only as its own token
    }

    #[test]
    fn months() {
        assert_eq!(year_month(0), (1970, 1));
        assert_eq!(month_key(1_796_662_080), "2026-12"); // 2026-12-07
        assert_eq!(month_key(951_782_400), "2000-02"); // 2000-02-29
        assert_eq!(month_key(-1), "1969-12");
    }

    #[test]
    fn folders() {
        let (a, b) = folder_keys(r"D:\Media\tv\x.mkv");
        assert_eq!(a.as_deref(), Some(r"D:\Media"));
        assert_eq!(b.as_deref(), Some(r"D:\Media\tv"));
        let (a, b) = folder_keys(r"D:\Media\x.mkv");
        assert_eq!(a.as_deref(), Some(r"D:\Media"));
        assert_eq!(b, None);
        assert_eq!(folder_keys(r"F:\x.mkv"), (None, None));
    }
}
