//! Folder listings: what's in a folder, how it sorts, and how sizes, dates
//! and kinds read. Pure logic plus `std::fs`, so it's unit tested on Linux.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub hidden: bool,
    pub readonly: bool,
    pub is_link: bool,
    /// A file that's only in the cloud (OneDrive and the like): reading it
    /// would download it, so previews and thumbnails leave it alone.
    pub cloud: bool,
    /// Lower-cased extension without the dot ("" for folders and dotfiles).
    pub ext: String,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Folder,
    Video,
    Image,
    Audio,
    Document,
    Code,
    Archive,
    App,
    Other,
}

pub const VIDEO_EXT: &[&str] = &[
    "mkv", "mp4", "avi", "mov", "wmv", "m4v", "ts", "m2ts", "mts", "webm", "flv", "mpg", "mpeg", "vob", "3gp", "ogv",
];
pub const IMAGE_EXT: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp", "tif", "tiff", "heic", "heif", "ico", "avif", "svg"];
/// Images the `image` crate decodes for thumbnails and the preview pane.
pub const DECODABLE_IMAGE_EXT: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp"];
const AUDIO_EXT: &[&str] = &["mp3", "flac", "wav", "m4a", "aac", "ogg", "opus", "aiff", "aif", "wma", "alac", "mid", "midi"];
const DOC_EXT: &[&str] = &["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "rtf", "odt", "ods", "odp", "epub", "csv", "log"];
const CODE_EXT: &[&str] = &[
    "rs", "py", "js", "ts", "mts", "cts", "tsx", "jsx", "json", "toml", "yaml", "yml", "html", "css", "c", "h", "cpp", "hpp", "cs", "go", "java", "kt",
    "swift", "rb", "php", "sh", "ps1", "bat", "cmd", "sql", "xml", "ini", "cfg", "lua",
];
const ARCHIVE_EXT: &[&str] = &["zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso", "img", "cab"];
const APP_EXT: &[&str] = &["exe", "msi", "msix", "appx", "lnk", "url", "appimage", "deb", "rpm", "dll", "sys"];
/// Files shown as text in the preview pane.
pub const TEXT_EXT: &[&str] = &[
    "txt", "md", "log", "csv", "rs", "py", "js", "ts", "tsx", "jsx", "json", "toml", "yaml", "yml", "html", "css", "c", "h", "cpp", "hpp",
    "cs", "go", "java", "kt", "swift", "rb", "php", "sh", "ps1", "bat", "cmd", "sql", "xml", "ini", "cfg", "lua", "srt", "vtt", "ass", "nfo",
    "gitignore", "env",
];

pub fn kind_of(ext: &str, is_dir: bool) -> Kind {
    if is_dir {
        return Kind::Folder;
    }
    let has = |list: &[&str]| list.contains(&ext);
    if has(VIDEO_EXT) {
        Kind::Video
    } else if has(IMAGE_EXT) {
        Kind::Image
    } else if has(AUDIO_EXT) {
        Kind::Audio
    } else if has(DOC_EXT) {
        Kind::Document
    } else if has(CODE_EXT) {
        Kind::Code
    } else if has(ARCHIVE_EXT) {
        Kind::Archive
    } else if has(APP_EXT) {
        Kind::App
    } else {
        Kind::Other
    }
}

/// `kind_of` for a file whose path is known: a `.ts` / `.mts` is a video only
/// if it is a transport stream, else TypeScript (see `tsniff.rs`). Reads
/// nothing on the UI thread.
pub fn kind_at(path: &Path, name: &str, ext: &str, is_dir: bool) -> Kind {
    if !is_dir && crate::tsniff::ambiguous(ext) && !path.as_os_str().is_empty() {
        return crate::tsniff::kind(path, name);
    }
    kind_of(ext, is_dir)
}

/// Lower-cased extension of a file name ("" when there's none, or for
/// dotfiles like `.gitignore`, which Explorer also treats as extension-less).
pub fn ext_of(name: &str) -> String {
    match name.rfind('.') {
        Some(0) | None => String::new(),
        Some(i) => name[i + 1..].to_ascii_lowercase(),
    }
}

/// What Explorer's Type column would say.
pub fn type_label(e: &Entry) -> String {
    if e.is_dir {
        return "Folder".into();
    }
    let k = match e.kind {
        Kind::Video => "Video",
        Kind::Image => "Image",
        Kind::Audio => "Audio",
        Kind::Document => "Document",
        Kind::Code => "Source",
        Kind::Archive => "Archive",
        Kind::App => "Application",
        _ => "File",
    };
    if e.ext.is_empty() {
        k.to_string()
    } else {
        format!("{} {}", e.ext.to_ascii_uppercase(), k.to_ascii_lowercase())
    }
}

impl Entry {
    pub fn from_path(path: &Path) -> std::io::Result<Entry> {
        let lmeta = std::fs::symlink_metadata(path)?;
        let is_link = lmeta.file_type().is_symlink();
        // Follow links for what the entry *is* (a link to a folder opens as one).
        // But not to another computer: it would be contacted, and the whole list
        // would wait for one that's off. The link knows what it leads to.
        let away = is_link && crate::links::is_one_away(path);
        let folder = away && leads_to_folder(&lmeta);
        let meta = if is_link && !away { std::fs::metadata(path).unwrap_or(lmeta) } else { lmeta };
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
        let mut e = Self::from_meta(path.to_path_buf(), name, &meta, is_link);
        if folder {
            (e.is_dir, e.size, e.ext) = (true, 0, String::new());
            e.kind = kind_at(path, &e.name, "", true);
        }
        Ok(e)
    }

    pub fn from_meta(path: PathBuf, name: String, meta: &std::fs::Metadata, is_link: bool) -> Entry {
        let is_dir = meta.is_dir();
        let ext = if is_dir { String::new() } else { ext_of(&name) };
        let (hidden, readonly) = attrs(&name, meta);
        Entry {
            kind: kind_at(&path, &name, &ext, is_dir),
            size: if is_dir { 0 } else { meta.len() },
            modified: meta.modified().ok(),
            created: meta.created().ok(),
            path,
            name,
            is_dir,
            hidden,
            readonly,
            is_link,
            cloud: !is_dir && crate::fileops::is_cloud_only(meta),
            ext,
        }
    }
}

#[cfg(windows)]
fn leads_to_folder(link: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::FileTypeExt;
    link.file_type().is_symlink_dir()
}

/// Only Windows has paths to other computers.
#[cfg(not(windows))]
fn leads_to_folder(_link: &std::fs::Metadata) -> bool {
    false
}

#[cfg(windows)]
fn attrs(_name: &str, meta: &std::fs::Metadata) -> (bool, bool) {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    let a = meta.file_attributes();
    (a & (HIDDEN | SYSTEM) != 0, meta.permissions().readonly())
}

#[cfg(not(windows))]
fn attrs(name: &str, meta: &std::fs::Metadata) -> (bool, bool) {
    (name.starts_with('.'), meta.permissions().readonly())
}

/// Read a folder. An entry that vanishes meanwhile is skipped; a listing cut
/// short (a share that went away) is an error, not a partial folder.
pub fn list_dir(dir: &Path) -> std::io::Result<Vec<Entry>> {
    #[cfg(windows)]
    if let Some(v) = win_list::list(dir) {
        return v;
    }
    list_dir_std(dir)
}

/// `list_dir` through `std::fs::read_dir` (every platform; long paths on Windows).
pub fn list_dir_std(dir: &Path) -> std::io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    for de in std::fs::read_dir(dir)? {
        let de = de?;
        let name = de.file_name().to_string_lossy().into_owned();
        let Ok(ft) = de.file_type() else { continue };
        let path = de.path();
        let entry = if ft.is_symlink() {
            Entry::from_path(&path).ok()
        } else {
            // On Windows DirEntry::metadata comes from the directory listing
            // itself (no extra file open), so this stays fast on big folders.
            de.metadata().ok().map(|m| Entry::from_meta(path, name, &m, false))
        };
        if let Some(e) = entry {
            out.push(e);
        }
    }
    Ok(out)
}

/// Windows: one `FindFirstFileExW` pass with `FindExInfoBasic` (no 8.3
/// short names) and `FIND_FIRST_EX_LARGE_FETCH` (bigger buffers per call),
/// building each `Entry` straight from `WIN32_FIND_DATAW`: one allocation
/// for the name and one for the path, no `DirEntry`/`Metadata` in between.
/// Same entries as `list_dir_std` (`tests::fast_listing_matches_std`).
#[cfg(windows)]
mod win_list {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
    };

    const ATTR_READONLY: u32 = 0x1;
    const ATTR_HIDDEN: u32 = 0x2;
    const ATTR_SYSTEM: u32 = 0x4;
    const ATTR_DIRECTORY: u32 = 0x10;
    const ATTR_REPARSE: u32 = 0x400;
    /// Set on every reparse tag that stands for another path (symlinks,
    /// junctions, WSL links); clear on cloud files. The test `std` uses.
    const TAG_NAME_SURROGATE: u32 = 0x2000_0000;
    /// 100 ns intervals between 1601-01-01 (FILETIME) and 1970-01-01.
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;

    pub fn filetime(lo: u32, hi: u32) -> SystemTime {
        let t = ((hi as u64) << 32) | lo as u64;
        // Seconds and the rest apart: 100 ns ticks times 100 overflow a u64 past 2554.
        let span = |ticks: u64| std::time::Duration::new(ticks / 10_000_000, (ticks % 10_000_000) as u32 * 100);
        if t >= EPOCH_DIFF {
            SystemTime::UNIX_EPOCH.checked_add(span(t - EPOCH_DIFF)).unwrap_or(SystemTime::UNIX_EPOCH)
        } else {
            SystemTime::UNIX_EPOCH.checked_sub(span(EPOCH_DIFF - t)).unwrap_or(SystemTime::UNIX_EPOCH)
        }
    }

    /// None: not handled here (a long path), use `list_dir_std`.
    pub fn list(dir: &Path) -> Option<std::io::Result<Vec<Entry>>> {
        let pattern = dir.join("*");
        if pattern.as_os_str().len() >= 240 {
            return None;
        }
        let wide: Vec<u16> = pattern.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut fd = WIN32_FIND_DATAW::default();
        // SAFETY: `wide` is NUL-terminated and `fd` outlives the call.
        let h = match unsafe { FindFirstFileExW(PCWSTR(wide.as_ptr()), FindExInfoBasic, &mut fd as *mut _ as *mut _, FindExSearchNameMatch, None, FIND_FIRST_EX_LARGE_FETCH) } {
            Ok(h) => h,
            Err(e) => {
                // An empty folder has no "*" match: that's not an error.
                const ERROR_FILE_NOT_FOUND: i32 = 2;
                if e.code().0 as u32 & 0xFFFF == ERROR_FILE_NOT_FOUND as u32 && dir.is_dir() {
                    return Some(Ok(Vec::new()));
                }
                return Some(Err(std::io::Error::from_raw_os_error((e.code().0 as u32 & 0xFFFF) as i32)));
            }
        };
        let mut out = Vec::new();
        let done = loop {
            let n = fd.cFileName.iter().position(|&c| c == 0).unwrap_or(fd.cFileName.len());
            let wname = &fd.cFileName[..n];
            if wname != [b'.' as u16] && wname != [b'.' as u16, b'.' as u16] {
                let name = String::from_utf16_lossy(wname);
                let a = fd.dwFileAttributes;
                let is_link = a & ATTR_REPARSE != 0 && fd.dwReserved0 & TAG_NAME_SURROGATE != 0;
                let path = if name.contains('\u{FFFD}') {
                    // Not valid UTF-16: keep the real name in the path.
                    let os: std::ffi::OsString = std::os::windows::ffi::OsStringExt::from_wide(wname);
                    dir.join(os)
                } else {
                    dir.join(&name)
                };
                let entry = if is_link {
                    Entry::from_path(&path).ok()
                } else {
                    let is_dir = a & ATTR_DIRECTORY != 0;
                    let ext = if is_dir { String::new() } else { ext_of(&name) };
                    Some(Entry {
                        kind: kind_at(&path, &name, &ext, is_dir),
                        size: if is_dir { 0 } else { ((fd.nFileSizeHigh as u64) << 32) | fd.nFileSizeLow as u64 },
                        modified: Some(filetime(fd.ftLastWriteTime.dwLowDateTime, fd.ftLastWriteTime.dwHighDateTime)),
                        created: Some(filetime(fd.ftCreationTime.dwLowDateTime, fd.ftCreationTime.dwHighDateTime)),
                        path,
                        name,
                        is_dir,
                        hidden: a & (ATTR_HIDDEN | ATTR_SYSTEM) != 0,
                        readonly: a & ATTR_READONLY != 0,
                        is_link: false,
                        cloud: !is_dir && crate::fileops::is_cloud_only_attrs(a),
                        ext,
                    })
                };
                if let Some(e) = entry {
                    out.push(e);
                }
            }
            // SAFETY: `h` is a live find handle and `fd` is valid to write.
            if let Err(e) = unsafe { FindNextFileW(h, &mut fd) } {
                // Anything but "no more files" (a share that went away) means
                // the list is cut short: say so instead of showing part of it.
                const ERROR_NO_MORE_FILES: u32 = 18;
                let code = e.code().0 as u32 & 0xFFFF;
                break if code == ERROR_NO_MORE_FILES { Ok(out) } else { Err(std::io::Error::from_raw_os_error(code as i32)) };
            }
        };
        // SAFETY: closes the handle opened above, once.
        let _ = unsafe { FindClose(h) };
        Some(done)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SortKey {
    #[default]
    Name,
    Modified,
    Type,
    Size,
    /// Date created (a details column).
    Created,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sort {
    pub key: SortKey,
    pub descending: bool,
    /// Folders first, like Explorer.
    pub folders_first: bool,
}

impl Default for Sort {
    fn default() -> Self {
        Self { key: SortKey::Name, descending: false, folders_first: true }
    }
}

/// Explorer-style "natural" comparison: case-insensitive, and runs of digits
/// compare by value, so `ep2` sorts before `ep10`.
///
/// Allocation-free: a sort of 100k names makes ~1.7M comparisons, so this
/// walks bytes in place (ASCII fast path, digit runs compared as slices) and
/// only decodes chars for non-ASCII text. Same order as the old char-by-char
/// version (`tests::natural_cmp_matches_reference`).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    loop {
        match (i < ab.len(), j < bb.len()) {
            (false, false) => return a.cmp(b),
            (false, true) => return Ordering::Less,
            (true, false) => return Ordering::Greater,
            _ => {}
        }
        let (x, y) = (ab[i], bb[j]);
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let (si, sj) = (i, j);
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }
            let trim = |d: &[u8]| -> usize { d.iter().take_while(|&&c| c == b'0').count() };
            let (na, nb) = (&ab[si + trim(&ab[si..i])..i], &bb[sj + trim(&bb[sj..j])..j]);
            let o = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if o != Ordering::Equal {
                return o;
            }
        } else if x.is_ascii() && y.is_ascii() {
            let o = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
            if o != Ordering::Equal {
                return o;
            }
            i += 1;
            j += 1;
        } else {
            // i and j sit on char boundaries: only whole chars and whole
            // digit runs are ever consumed.
            let cx = a[i..].chars().next().unwrap_or_default();
            let cy = b[j..].chars().next().unwrap_or_default();
            let o = cx.to_lowercase().cmp(cy.to_lowercase());
            if o != Ordering::Equal {
                return o;
            }
            i += cx.len_utf8();
            j += cy.len_utf8();
        }
    }
}

fn kind_word(e: &Entry) -> &'static str {
    if e.is_dir {
        return "Folder";
    }
    match e.kind {
        Kind::Video => "Video",
        Kind::Image => "Image",
        Kind::Audio => "Audio",
        Kind::Document => "Document",
        Kind::Code => "Source",
        Kind::Archive => "Archive",
        Kind::App => "Application",
        _ => "File",
    }
}

/// Compares what `type_label` would say for two entries, without building
/// either string (sorting by Type used to format two labels per comparison).
pub fn type_cmp(a: &Entry, b: &Entry) -> Ordering {
    fn bytes(e: &Entry) -> impl Iterator<Item = u8> + '_ {
        let w = kind_word(e);
        let plain = e.is_dir || e.ext.is_empty();
        let ext = if plain { "" } else { e.ext.as_str() };
        let sep: &[u8] = if plain { b"" } else { b" " };
        ext.bytes()
            .map(|c| c.to_ascii_uppercase())
            .chain(sep.iter().copied())
            .chain(w.bytes().map(move |c| if plain { c } else { c.to_ascii_lowercase() }))
    }
    bytes(a).cmp(bytes(b))
}

/// The order `sort_entries` puts two entries in.
pub fn entry_cmp(a: &Entry, b: &Entry, sort: Sort) -> Ordering {
    if sort.folders_first && a.is_dir != b.is_dir {
        return b.is_dir.cmp(&a.is_dir);
    }
    let o = match sort.key {
        SortKey::Name => natural_cmp(&a.name, &b.name),
        SortKey::Modified => a.modified.cmp(&b.modified),
        SortKey::Type => type_cmp(a, b),
        SortKey::Size => a.size.cmp(&b.size),
        SortKey::Created => a.created.cmp(&b.created),
    }
    .then_with(|| natural_cmp(&a.name, &b.name));
    if sort.descending {
        o.reverse()
    } else {
        o
    }
}

pub fn sort_entries(v: &mut [Entry], sort: Sort) {
    v.sort_by(|a, b| entry_cmp(a, b, sort));
}

/// Merge `new` into the already sorted `old`, as a stable sort of `old`
/// followed by `new` would order them, without re-sorting `old`: sort the
/// (small) new batch, binary-search where each lands, then move runs.
/// `cmp` must be the order `old` is in.
pub fn merge_sorted(old: Vec<Entry>, mut new: Vec<Entry>, cmp: impl Fn(&Entry, &Entry) -> Ordering) -> Vec<Entry> {
    new.sort_by(&cmp);
    if old.is_empty() {
        return new;
    }
    let at: Vec<usize> = new.iter().map(|y| old.partition_point(|x| cmp(x, y) != Ordering::Greater)).collect();
    let mut out = Vec::with_capacity(old.len() + new.len());
    let mut rest = old.into_iter();
    let mut taken = 0;
    for (y, p) in new.into_iter().zip(at) {
        out.extend(rest.by_ref().take(p - taken));
        taken = p;
        out.push(y);
    }
    out.extend(rest);
    out
}

/// Does `name` match a search typed by the user? Space-separated words must
/// all appear (case-insensitive); `*` and `?` work as wildcards.
pub fn matches_filter(name: &str, filter: &str) -> bool {
    let name = name.to_lowercase();
    filter.split_whitespace().all(|w| {
        let w = w.to_lowercase();
        if w.contains('*') || w.contains('?') {
            wildcard(&name, &w)
        } else {
            name.contains(&w)
        }
    })
}

/// Glob match where the pattern may match anywhere unless anchored by its
/// own `*`s: `*.mkv` means "ends with .mkv", `ep?` means "contains ep + one char".
pub fn wildcard(text: &str, pat: &str) -> bool {
    let pat = if pat.starts_with('*') { pat.to_string() } else { format!("*{pat}") };
    let pat = if pat.ends_with('*') || pat.contains('.') { pat } else { format!("{pat}*") };
    // Only `?` can land inside a character; `*` and literals work on bytes.
    if pat.contains('?') && !text.is_ascii() {
        return glob_chars(text.as_bytes(), pat.as_bytes());
    }
    glob(text.as_bytes(), pat.as_bytes())
}

/// `glob` for text that isn't all ASCII: `?` takes one whole character, and
/// a `*` only ever ends between characters.
fn glob_chars(t: &[u8], p: &[u8]) -> bool {
    // Bytes in the character starting at `i` (`t` is valid UTF-8).
    let step = |i: usize| 1 + t[i + 1..].iter().take_while(|&&b| b & 0xC0 == 0x80).count();
    let (mut ti, mut pi, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && p[pi] == b'?' {
            ti += step(ti);
            pi += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            ti += 1;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += step(mark);
            ti = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

fn glob(t: &[u8], p: &[u8]) -> bool {
    let (mut ti, mut pi, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// 1.4 GB, 812 MB, 3.1 KB: decimal-ish units the way Explorer shows them
/// (powers of 1024, labelled KB/MB/GB).
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["bytes", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return if bytes == 1 { "1 byte".into() } else { format!("{bytes} bytes") };
    }
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", UNITS[u])
    } else if v >= 10.0 {
        format!("{v:.1} {}", UNITS[u])
    } else {
        format!("{v:.2} {}", UNITS[u])
    }
}

/// "Today 14:05", "Yesterday 09:12", "Mon 18:40" within the week, else a date.
pub fn human_time(t: Option<SystemTime>) -> String {
    let Some(t) = t else { return String::new() };
    let dt: chrono::DateTime<chrono::Local> = t.into();
    let now = chrono::Local::now();
    let days = (now.date_naive() - dt.date_naive()).num_days();
    match days {
        0 => format!("Today {}", dt.format("%H:%M")),
        1 => format!("Yesterday {}", dt.format("%H:%M")),
        2..=6 => dt.format("%a %H:%M").to_string(),
        _ => dt.format("%Y-%m-%d %H:%M").to_string(),
    }
}

pub fn full_time(t: Option<SystemTime>) -> String {
    let Some(t) = t else { return "—".into() };
    let dt: chrono::DateTime<chrono::Local> = t.into();
    dt.format("%A, %B %-d, %Y at %H:%M:%S").to_string()
}

/// A name for a copy that doesn't clash with what's in `dir`:
/// `photo.jpg` → `photo (2).jpg` → `photo (3).jpg`...
pub fn unique_name(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    // Strip an existing " (N)" so copies of copies don't stack up.
    let base = match stem.rfind(" (") {
        Some(i) if stem.ends_with(')') && stem[i + 2..stem.len() - 1].chars().all(|c| c.is_ascii_digit()) => &stem[..i],
        _ => stem,
    };
    (2..).map(|n| dir.join(format!("{base} ({n}){ext}"))).find(|p| !p.exists()).expect("unbounded")
}

/// Names Windows refuses (and characters it won't take in a file name).
/// Checked everywhere so a folder made on Linux can still be copied to Windows.
pub fn invalid_name(name: &str) -> Option<&'static str> {
    let t = name.trim();
    if t.is_empty() {
        return Some("A name can't be empty.");
    }
    if t == "." || t == ".." {
        return Some("That name is reserved.");
    }
    if name.chars().any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32) {
        return Some("A name can't contain any of these characters: \\ / : * ? \" < > |");
    }
    let stem = t.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"];
    let numbered = ["COM", "LPT"];
    if reserved.contains(&stem.as_str())
        // `get` (not `[..3]`): a name like "Zoë" is 4 bytes with byte 3 inside a char.
        || (stem.len() == 4 && stem.get(..3).is_some_and(|s| numbered.contains(&s)) && stem.as_bytes()[3].is_ascii_digit() && stem.as_bytes()[3] != b'0')
    {
        return Some("That name is reserved by Windows.");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Some("A name can't end with a dot or a space.");
    }
    None
}

/// Turn what someone typed in the address bar into a folder path:
/// `~`, `%USERPROFILE%`-style variables, `$HOME`, and the Windows
/// shell names Explorer accepts (`Desktop`, `Downloads`...).
pub fn resolve_typed_path(typed: &str, current: &Path) -> PathBuf {
    let t = typed.trim().trim_matches('"');
    let lower = t.to_ascii_lowercase();
    let known = match lower.as_str() {
        "desktop" | "shell:desktop" => dirs::desktop_dir(),
        "documents" | "shell:personal" => dirs::document_dir(),
        "downloads" | "shell:downloads" => dirs::download_dir(),
        "pictures" | "shell:my pictures" => dirs::picture_dir(),
        "music" | "shell:my music" => dirs::audio_dir(),
        "videos" | "shell:my video" => dirs::video_dir(),
        "home" | "~" => dirs::home_dir(),
        _ => None,
    };
    if let Some(k) = known {
        return k;
    }
    let mut s = expand_vars(t);
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        if let Some(h) = dirs::home_dir() {
            s = h.join(rest).to_string_lossy().into_owned();
        }
    }
    // "C:" alone means the drive's root, as in Explorer.
    if s.len() == 2 && s.as_bytes()[1] == b':' {
        s.push('\\');
    }
    let p = PathBuf::from(&s);
    if p.is_absolute() || s.starts_with("\\\\") {
        p
    } else {
        current.join(p)
    }
}

fn expand_vars(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        let after = &rest[i + 1..];
        match after.find('%') {
            Some(j) if j > 0 => {
                let name = &after[..j];
                out.push_str(&rest[..i]);
                match std::env::var(name) {
                    Ok(v) => out.push_str(&v),
                    Err(_) => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[j + 1..];
            }
            _ => {
                out.push_str(&rest[..=i]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    if let Some(stripped) = out.strip_prefix("$HOME") {
        if let Some(h) = dirs::home_dir() {
            return format!("{}{stripped}", h.display());
        }
    }
    out
}

/// Breadcrumb pieces of a path: (label, path up to and including it).
pub fn crumbs(path: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut acc = PathBuf::new();
    for c in path.components() {
        acc.push(c.as_os_str());
        let label = match c {
            std::path::Component::Prefix(p) => p.as_os_str().to_string_lossy().trim_end_matches('\\').to_string(),
            std::path::Component::RootDir => {
                if out.is_empty() {
                    "/".to_string()
                } else {
                    continue;
                }
            }
            other => other.as_os_str().to_string_lossy().into_owned(),
        };
        out.push((label, acc.clone()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Windows fast listing reads exactly what `read_dir` reads.
    #[cfg(windows)]
    #[test]
    fn fast_listing_matches_std() {
        let dir = std::env::temp_dir().join(format!("trees-fastlist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub folder")).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        std::fs::write(dir.join("Ünïcode ✓.mkv"), vec![0u8; 70_000]).unwrap();
        std::fs::write(dir.join("ro.md"), b"x").unwrap();
        let mut p = std::fs::metadata(dir.join("ro.md")).unwrap().permissions();
        p.set_readonly(true);
        std::fs::set_permissions(dir.join("ro.md"), p.clone()).unwrap();
        std::fs::write(dir.join(".hidden"), b"").unwrap();
        let key = |v: &mut Vec<Entry>| {
            v.sort_by(|a, b| a.name.cmp(&b.name));
            v.iter().map(|e| (e.path.clone(), e.name.clone(), e.is_dir, e.size, e.modified, e.created, e.hidden, e.readonly, e.is_link, e.ext.clone(), e.kind)).collect::<Vec<_>>()
        };
        let mut fast = list_dir(&dir).unwrap();
        let mut slow = list_dir_std(&dir).unwrap();
        assert_eq!(fast.len(), 5);
        assert_eq!(key(&mut fast), key(&mut slow));
        let empty = dir.join("sub folder");
        assert!(list_dir(&empty).unwrap().is_empty(), "an empty folder lists as empty");
        assert!(list_dir(&dir.join("missing")).is_err());
        p.set_readonly(false);
        std::fs::set_permissions(dir.join("ro.md"), p).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A junction (no admin rights needed) is a link in both listings, and
    /// dates past 2554 don't overflow.
    #[cfg(windows)]
    #[test]
    fn fast_listing_links_and_far_dates() {
        let dir = std::env::temp_dir().join(format!("trees-fastlink-{}", std::process::id()));
        let _ = std::fs::remove_dir(dir.join("junction"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("target")).unwrap();
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(dir.join("junction")).arg(dir.join("target")).output().unwrap();
        assert!(made.status.success(), "{made:?}");
        let links = |v: Vec<Entry>| {
            let mut l: Vec<_> = v.into_iter().map(|e| (e.name, e.is_link, e.is_dir)).collect();
            l.sort();
            l
        };
        let fast = links(list_dir(&dir).unwrap());
        assert_eq!(fast, links(list_dir_std(&dir).unwrap()));
        assert_eq!(fast[0], ("junction".to_string(), true, true));
        std::fs::remove_dir(dir.join("junction")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(win_list::filetime(u32::MAX, 0x7FFF_FFFF) > std::time::SystemTime::now());
    }

    /// Listing them asks nobody else.
    #[cfg(windows)]
    #[test]
    fn links_to_other_computers_are_listed_without_going_there() {
        let Some(dir) = crate::links::tests::links("list") else { return };
        let t = std::time::Instant::now();
        for list in [list_dir(&dir).unwrap(), list_dir_std(&dir).unwrap()] {
            let what = |n: &str| list.iter().find(|e| e.name == n).map(|e| (e.is_link, e.is_dir, e.ext.as_str(), e.size > 0)).unwrap();
            assert_eq!(what("away"), (true, true, "", false));
            assert_eq!(what("away.png"), (true, false, "png", false));
            assert_eq!(what("here"), (true, true, "", false));
            assert_eq!(what("here.txt"), (true, false, "txt", true));
        }
        assert!(t.elapsed() < std::time::Duration::from_secs(10), "{:?}", t.elapsed());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The comparator `natural_cmp` replaced, kept to pin the order.
    fn natural_cmp_reference(a: &str, b: &str) -> Ordering {
        let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
        loop {
            match (ai.peek().copied(), bi.peek().copied()) {
                (None, None) => return a.cmp(b),
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
                (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                    let na: String = std::iter::from_fn(|| ai.next_if(|c| c.is_ascii_digit())).collect();
                    let nb: String = std::iter::from_fn(|| bi.next_if(|c| c.is_ascii_digit())).collect();
                    let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                    let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                (Some(x), Some(y)) => {
                    let o = x.to_lowercase().cmp(y.to_lowercase());
                    if o != Ordering::Equal {
                        return o;
                    }
                    ai.next();
                    bi.next();
                }
            }
        }
    }

    #[test]
    fn natural_cmp_matches_reference() {
        let mut names: Vec<String> = (0..3000).map(|i| crate::perfbench::fixture_name(i).0).collect();
        for s in [
            "", "a", "A", "a1", "a01", "a001", "a1b", "a01b", "a10", "a2", "ep2", "Ep10", "ÄBC", "äbc", "abc", "Zebra", "ß", "ss", "İ", "i",
            "日本語 2", "日本語 10", "über 3", "Über 03", "x٣", "x3", "file.TXT", "file.txt", "0", "00", "000x", "9", "a-b", "a_b", "a b", "😀1",
            "😀01", "Ωmega", "ωmega",
        ] {
            names.push(s.to_string());
        }
        for a in &names[2900..] {
            for b in &names {
                assert_eq!(natural_cmp(a, b), natural_cmp_reference(a, b), "{a:?} vs {b:?}");
            }
        }
        let mut x = names.clone();
        let mut y = names.clone();
        x.sort_by(|a, b| natural_cmp(a, b));
        y.sort_by(|a, b| natural_cmp_reference(a, b));
        assert_eq!(x, y);
    }

    #[test]
    fn type_cmp_matches_type_label_order() {
        let mut v: Vec<Entry> = ["a.MKV", "b.mkv", "c.jpg", "README", "d.zip", "e.rs", "f.exe", "g.weird", "h.ünï", ".env", "x.7z", "y.m4a"]
            .iter()
            .map(|n| e(n, false, 1))
            .chain([e("Folder A", true, 0), e("zdir", true, 0)])
            .collect();
        v.extend(crate::perfbench::fake_entries(500));
        for a in &v {
            for b in &v {
                assert_eq!(type_cmp(a, b), type_label(a).cmp(&type_label(b)), "{} vs {}", a.name, b.name);
            }
        }
    }

    fn e(name: &str, is_dir: bool, size: u64) -> Entry {
        let ext = if is_dir { String::new() } else { ext_of(name) };
        Entry {
            path: PathBuf::from(name),
            name: name.into(),
            is_dir,
            size,
            modified: None,
            created: None,
            hidden: false,
            readonly: false,
            is_link: false,
            cloud: false,
            kind: kind_of(&ext, is_dir),
            ext,
        }
    }

    #[test]
    fn question_mark_is_one_character() {
        // One byte used to match: "?" missed é (2 bytes), € (3) and emoji (4).
        for c in ["a", "é", "€", "日", "🦊"] {
            assert!(wildcard(&format!("x{c}y.txt"), "x?y.txt"), "{c}");
            assert!(!wildcard(&format!("x{c}{c}y.txt"), "x?y.txt"), "{c} twice");
            assert!(wildcard(&format!("x{c}{c}y.txt"), "x??y.txt"), "{c} twice");
            // A `*` can't stop halfway through a character.
            assert!(!wildcard(&format!("{c}x"), "??x"), "{c}x is two characters");
        }
        assert!(wildcard("été 2026.jpg", "?t? *.jpg"));
        assert!(matches_filter("Café.txt", "caf?.txt"));
        assert!(!matches_filter("Café.txt", "caf??.txt"));
        assert!(wildcard("ünï", "*ï") && wildcard("ünï", "ü*ï"));
    }

    /// OFFLINE is one of the cloud-only marks, and one a test can set itself.
    #[cfg(windows)]
    #[test]
    fn listings_carry_the_cloud_mark() {
        let d = std::env::temp_dir().join(format!("trees-cloudmark-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("dir")).unwrap();
        std::fs::write(d.join("cloud.txt"), "x").unwrap();
        std::fs::write(d.join("local.txt"), "x").unwrap();
        crate::cloud::mark_for_test(&d.join("cloud.txt"), true);
        for list in [list_dir(&d).unwrap(), list_dir_std(&d).unwrap()] {
            let cloud: Vec<_> = list.iter().filter(|e| e.cloud).map(|e| e.name.as_str()).collect();
            assert_eq!(cloud, ["cloud.txt"]);
        }
        assert!(Entry::from_path(&d.join("cloud.txt")).unwrap().cloud);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn natural_sort_orders_numbers_by_value() {
        let mut v = vec!["ep10.mkv", "ep2.mkv", "Ep1.mkv", "ep02b.mkv", "alpha"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["alpha", "Ep1.mkv", "ep2.mkv", "ep02b.mkv", "ep10.mkv"]);
    }

    #[test]
    fn folders_first_then_size_descending() {
        let mut v = vec![e("small.txt", false, 5), e("zdir", true, 0), e("big.mkv", false, 500), e("adir", true, 0)];
        sort_entries(&mut v, Sort { key: SortKey::Size, descending: true, folders_first: true });
        let names: Vec<_> = v.iter().map(|e| e.name.as_str()).collect();
        // Folders still first; among folders, a descending sort reverses names.
        assert_eq!(names, ["zdir", "adir", "big.mkv", "small.txt"]);
    }

    #[test]
    fn kinds_and_extensions() {
        assert_eq!(ext_of("Movie.MKV"), "mkv");
        assert_eq!(ext_of(".gitignore"), "");
        assert_eq!(ext_of("README"), "");
        assert_eq!(kind_of("mkv", false), Kind::Video);
        assert_eq!(kind_of("jpg", false), Kind::Image);
        assert_eq!(kind_of("", true), Kind::Folder);
        assert_eq!(type_label(&e("a.mp4", false, 1)), "MP4 video");
    }

    #[test]
    fn filter_words_and_wildcards() {
        assert!(matches_filter("The.Office.S02E03.mkv", "office s02"));
        assert!(!matches_filter("The.Office.S02E03.mkv", "office s03"));
        assert!(matches_filter("clip.mkv", "*.mkv"));
        assert!(!matches_filter("clip.mkv.part", "*.mkv"));
        assert!(matches_filter("ep7.mp4", "ep?"));
    }

    #[test]
    fn sizes_read_like_explorer() {
        assert_eq!(human_size(0), "0 bytes");
        assert_eq!(human_size(1), "1 byte");
        assert_eq!(human_size(1536), "1.50 KB");
        assert_eq!(human_size(15 * 1024 * 1024), "15.0 MB");
        assert_eq!(human_size(300 * 1024 * 1024 * 1024), "300 GB");
    }

    #[test]
    fn unique_names_count_up() {
        let d = std::env::temp_dir().join(format!("trees-uniq-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.txt"), "").unwrap();
        assert_eq!(unique_name(&d, "a.txt"), d.join("a (2).txt"));
        std::fs::write(d.join("a (2).txt"), "").unwrap();
        assert_eq!(unique_name(&d, "a (2).txt"), d.join("a (3).txt"));
        assert_eq!(unique_name(&d, "new.txt"), d.join("new.txt"));
        std::fs::create_dir(d.join("Folder")).unwrap();
        assert_eq!(unique_name(&d, "Folder"), d.join("Folder (2)"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn windows_name_rules() {
        assert!(invalid_name("ok name.txt").is_none());
        assert!(invalid_name("a:b").is_some());
        assert!(invalid_name("CON").is_some());
        assert!(invalid_name("con.txt").is_some());
        assert!(invalid_name("COM1").is_some());
        assert!(invalid_name("COM0").is_none());
        assert!(invalid_name("trailing.").is_some());
        assert!(invalid_name("  ").is_some());
        // Hunt A A1: 4-byte stems with a multi-byte char at byte 2-3 used to panic.
        for ok in ["Leó.txt", "Zoë", "Joé", "Noé", "abé.txt", "COMé", "LPé", "日本", "é", "ab😀"] {
            assert!(invalid_name(ok).is_none(), "{ok}");
        }
        assert!(invalid_name("lpt9.txt").is_some());
    }

    #[test]
    fn typed_paths_expand() {
        std::env::set_var("TREES_TEST_DIR", "/tmp/x");
        assert_eq!(resolve_typed_path("%TREES_TEST_DIR%/y", Path::new("/")), PathBuf::from("/tmp/x/y"));
        assert_eq!(resolve_typed_path("sub", Path::new("/base")), PathBuf::from("/base/sub"));
        assert_eq!(resolve_typed_path("100% done", Path::new("/b")), PathBuf::from("/b/100% done"));
    }

    #[test]
    fn crumbs_split_path() {
        let c = crumbs(Path::new("/home/user/Videos"));
        let labels: Vec<_> = c.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, ["/", "home", "user", "Videos"]);
        assert_eq!(c[2].1, PathBuf::from("/home/user"));
    }

    #[test]
    fn list_dir_reads_entries() {
        let d = std::env::temp_dir().join(format!("trees-list-{}", std::process::id()));
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("v.mp4"), b"1234").unwrap();
        let mut v = list_dir(&d).unwrap();
        sort_entries(&mut v, Sort::default());
        assert_eq!(v.len(), 2);
        assert!(v[0].is_dir && v[0].name == "sub");
        assert_eq!((v[1].kind, v[1].size), (Kind::Video, 4));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
