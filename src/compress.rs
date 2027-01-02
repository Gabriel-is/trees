//! Compression estimate: how much a folder (or a selection) would shrink if
//! it were compressed.
//!
//! Files are grouped by extension. Types that are already compressed
//! (video, jpg/png, mp3, zip/7z, Office files...) are skipped: they count
//! at full size. For the rest, a few files per type are sampled (a chunk
//! from the start and one from the middle, a bounded number of bytes in
//! all), the chunks are compressed in memory with LZ4 (small, fast, pure
//! Rust), and each type's ratio is applied to its total size. Nothing is
//! written anywhere. Runs on its own thread and can be cancelled.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::entries;
use crate::folderinfo::group;

/// Bytes read from one chunk of a file.
const CHUNK: usize = 64 * 1024;
/// Files sampled per type, and bytes sampled per type and in all.
const FILES_PER_TYPE: usize = 6;
const BYTES_PER_TYPE: u64 = 2 * 1024 * 1024;
const BYTES_TOTAL: u64 = 24 * 1024 * 1024;
/// The walk stops after this many files (the estimate says it's partial).
const MAX_FILES: u64 = 400_000;
/// Files this small are sampled only when nothing bigger of the type is
/// around: tiny files rarely save anything on disk (clusters are 4 KB).
const SMALL: u64 = 4096;

/// Types that are compressed already: recompressing them gains nothing.
pub fn already_compressed(ext: &str) -> bool {
    entries::VIDEO_EXT.contains(&ext)
        || matches!(
            ext,
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "avif" | "jxl"
                | "mp3" | "aac" | "m4a" | "ogg" | "opus" | "flac" | "wma" | "alac"
                | "zip" | "7z" | "rar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "lz4" | "cab" | "br"
                | "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" | "epub" | "jar" | "apk" | "nupkg" | "whl"
                | "msi" | "msix" | "appx" | "crx" | "pak"
        )
}

/// One file type's share and what its samples did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Group {
    /// The extension ("" for none).
    pub ext: String,
    pub files: u64,
    pub bytes: u64,
    /// Bytes read for samples, and what they compressed to.
    pub sample_in: u64,
    pub sample_out: u64,
    /// Already compressed: not sampled, counted at full size.
    pub skipped: bool,
}

impl Group {
    /// Its estimated compressed size. Unsampled types are assumed not to
    /// shrink (an estimate should never promise what it didn't measure).
    pub fn estimated(&self) -> u64 {
        if self.skipped || self.sample_in == 0 {
            return self.bytes;
        }
        let ratio = (self.sample_out as f64 / self.sample_in as f64).min(1.0);
        (self.bytes as f64 * ratio).round() as u64
    }

    pub fn saved(&self) -> u64 {
        self.bytes - self.estimated().min(self.bytes)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Estimate {
    pub paths: Vec<PathBuf>,
    pub bytes: u64,
    pub files: u64,
    /// The estimated size compressed.
    pub compressed: u64,
    /// Bytes in already-compressed types.
    pub skipped_bytes: u64,
    pub sampled_bytes: u64,
    /// Every group, biggest saving first.
    pub groups: Vec<Group>,
    /// The walk stopped early (too many files, or unreadable folders).
    pub partial: bool,
    pub seconds: f64,
}

/// Sum the groups up into an estimate (the pure part, for tests).
pub fn extrapolate(mut groups: Vec<Group>) -> Estimate {
    groups.sort_by(|a, b| b.saved().cmp(&a.saved()).then(b.bytes.cmp(&a.bytes)));
    Estimate {
        bytes: groups.iter().map(|g| g.bytes).sum(),
        files: groups.iter().map(|g| g.files).sum(),
        compressed: groups.iter().map(Group::estimated).sum(),
        skipped_bytes: groups.iter().filter(|g| g.skipped).map(|g| g.bytes).sum(),
        sampled_bytes: groups.iter().map(|g| g.sample_in).sum(),
        groups,
        ..Estimate::default()
    }
}

impl Estimate {
    pub fn saved(&self) -> u64 {
        self.bytes.saturating_sub(self.compressed)
    }

    /// The saving as a share of the total (0..1).
    pub fn share(&self) -> f64 {
        if self.bytes == 0 { 0.0 } else { self.saved() as f64 / self.bytes as f64 }
    }

    /// "About 3.2 GB of 10 GB (32%)".
    pub fn headline(&self) -> String {
        if self.bytes == 0 {
            return "Nothing to compress here.".into();
        }
        format!("About {} of {} could be saved ({:.0}%)", entries::human_size(self.saved()), entries::human_size(self.bytes), self.share() * 100.0)
    }

    /// The biggest savers: (".log", saved, of bytes).
    pub fn top(&self, n: usize) -> Vec<&Group> {
        self.groups.iter().filter(|g| g.saved() > 0).take(n).collect()
    }

    pub fn to_text(&self) -> String {
        let mut s = String::new();
        for p in &self.paths {
            s.push_str(&format!("{}\n", p.display()));
        }
        s.push_str(&format!("{}\n", self.headline()));
        s.push_str(&format!("{} files; {} already compressed (skipped); {} sampled\n", group(self.files), entries::human_size(self.skipped_bytes), entries::human_size(self.sampled_bytes)));
        for g in self.top(8) {
            s.push_str(&format!("  {:<8} {} of {}\n", ext_label(&g.ext), entries::human_size(g.saved()), entries::human_size(g.bytes)));
        }
        if self.partial {
            s.push_str("(part of it was counted; the real saving may be bigger)\n");
        }
        s.push_str("Estimated with a fast compressor; Windows' built-in compression usually saves somewhat less.\n");
        s
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "paths": self.paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "bytes": self.bytes,
            "files": self.files,
            "estimated_compressed_bytes": self.compressed,
            "estimated_saved_bytes": self.saved(),
            "already_compressed_bytes": self.skipped_bytes,
            "sampled_bytes": self.sampled_bytes,
            "partial": self.partial,
            "codec": "lz4 (estimate)",
            "types": self.groups.iter().take(20).map(|g| serde_json::json!({
                "ext": g.ext, "files": g.files, "bytes": g.bytes, "skipped": g.skipped,
                "estimated_saved_bytes": g.saved(),
            })).collect::<Vec<_>>(),
        })
    }
}

pub fn ext_label(ext: &str) -> String {
    if ext.is_empty() { "(no ext)".into() } else { format!(".{ext}") }
}

/// A running (or finished) estimate.
pub struct Job {
    pub paths: Vec<PathBuf>,
    pub cancel: AtomicBool,
    pub done: AtomicBool,
    pub files: AtomicU64,
    pub sampled: AtomicU64,
    pub result: Mutex<Option<Estimate>>,
}

impl Job {
    pub fn result(&self) -> Option<Estimate> {
        self.result.lock().unwrap().clone()
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }
}

/// Start estimating `paths` (folders and files) on a thread; `repaint` is
/// called when it's done.
pub fn start(paths: Vec<PathBuf>, repaint: impl Fn() + Send + 'static) -> Arc<Job> {
    let job = Arc::new(Job { paths, cancel: AtomicBool::new(false), done: AtomicBool::new(false), files: AtomicU64::new(0), sampled: AtomicU64::new(0), result: Mutex::new(None) });
    let j = job.clone();
    let work = move || {
        // Over, whatever happens: it would count as running for good.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&j))).ok().flatten();
        *j.result.lock().unwrap() = r;
        j.done.store(true, Ordering::Release);
        repaint();
    };
    if !crate::saver::start("compress-estimate", work) {
        job.done.store(true, Ordering::Release);
    }
    job
}

#[derive(Default)]
struct Acc {
    files: u64,
    bytes: u64,
    /// Candidates to sample: (size, path); a few, biggest kept.
    picks: Vec<(u64, PathBuf)>,
}

/// Walk and sample (blocking). None if cancelled.
pub fn run(job: &Job) -> Option<Estimate> {
    #[cfg(test)]
    assert!(!job.paths[0].ends_with("crashes"), "a test's crash");
    let t0 = Instant::now();
    let mut by_ext: HashMap<String, Acc> = HashMap::new();
    let mut partial = false;
    let mut stack: Vec<PathBuf> = Vec::new();
    let add = |p: &Path, md: &std::fs::Metadata, by_ext: &mut HashMap<String, Acc>| {
        let size = md.len();
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let ext = entries::ext_of(&name);
        let a = by_ext.entry(ext).or_default();
        a.files += 1;
        a.bytes += size;
        job.files.fetch_add(1, Ordering::Relaxed);
        // Sampling a cloud-only file would download it (review H10).
        // Online-only files are counted but never picked.
        if crate::fileops::is_cloud_only(md) {
            return;
        }
        // Keep a spread of sizes: the biggest few, plus whatever came first.
        if a.picks.len() < FILES_PER_TYPE * 2 {
            a.picks.push((size, p.to_path_buf()));
        } else if let Some(min) = a.picks.iter_mut().min_by_key(|x| x.0) {
            if size > min.0 {
                *min = (size, p.to_path_buf());
            }
        }
    };
    for p in roots(&job.paths) {
        // A link the user picked (a junction to a folder) is followed; links
        // met inside the walk are not (hunt B B6).
        match std::fs::metadata(&p) {
            Ok(m) if m.is_dir() => stack.push(p),
            Ok(m) if m.is_file() => add(&p, &m, &mut by_ext),
            _ => partial = true,
        }
    }
    while let Some(dir) = stack.pop() {
        if job.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            partial = true;
            continue;
        };
        for de in rd.flatten() {
            let Ok(ft) = de.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(de.path());
            } else if let Ok(m) = de.metadata() {
                add(&de.path(), &m, &mut by_ext);
            }
        }
        if job.files.load(Ordering::Relaxed) >= MAX_FILES {
            partial = true;
            break;
        }
    }

    // Sample: types with the most bytes first, so the budget goes where the space is.
    let mut exts: Vec<(String, Acc)> = by_ext.into_iter().collect();
    exts.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes));
    let mut total_sampled = 0u64;
    let mut groups = Vec::new();
    let mut buf = vec![0u8; CHUNK];
    for (ext, mut a) in exts {
        let skipped = already_compressed(&ext);
        let mut g = Group { ext, files: a.files, bytes: a.bytes, skipped, ..Group::default() };
        if !skipped && total_sampled < BYTES_TOTAL {
            a.picks.sort_by(|x, y| y.0.cmp(&x.0));
            let any_big = a.picks.iter().any(|p| p.0 >= SMALL);
            for (size, path) in a.picks.iter().filter(|p| !any_big || p.0 >= SMALL).take(FILES_PER_TYPE) {
                if job.cancel.load(Ordering::Relaxed) {
                    return None;
                }
                if g.sample_in >= BYTES_PER_TYPE || total_sampled >= BYTES_TOTAL {
                    break;
                }
                let (i, o) = sample_file(path, *size, &mut buf);
                g.sample_in += i;
                g.sample_out += o;
                total_sampled += i;
                job.sampled.fetch_add(i, Ordering::Relaxed);
            }
        }
        groups.push(g);
    }
    let mut e = extrapolate(groups);
    e.paths = job.paths.clone();
    e.partial = partial;
    e.seconds = t0.elapsed().as_secs_f64();
    Some(e)
}

/// The paths to walk: each once, and none inside another (hunt B B4: a
/// folder plus its subfolder, or the same folder twice, was counted twice).
/// Compared by where they really are (links, `..`, case and `\\?\` spellings
/// resolved); paths that can't be resolved are kept as given.
pub fn roots(paths: &[PathBuf]) -> Vec<PathBuf> {
    let key = |p: &Path| -> PathBuf {
        let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let s = c.to_string_lossy().into_owned();
        let s = s.strip_prefix(r"\\?\UNC\").map(|r| format!(r"\\{r}")).unwrap_or_else(|| s.strip_prefix(r"\\?\").unwrap_or(&s).to_string());
        PathBuf::from(if cfg!(windows) { s.to_lowercase() } else { s })
    };
    let mut keyed: Vec<(PathBuf, &PathBuf)> = paths.iter().map(|p| (key(p), p)).collect();
    // Shortest first, so a folder comes before anything inside it.
    keyed.sort_by_key(|(k, _)| k.components().count());
    let mut kept: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (k, p) in keyed {
        if !kept.iter().any(|(kk, _)| k.starts_with(kk)) {
            kept.push((k, p.clone()));
        }
    }
    // Back in the order they were given.
    let mut out: Vec<PathBuf> = Vec::new();
    for p in paths {
        if kept.iter().any(|(_, kp)| kp == p) && !out.contains(p) {
            out.push(p.clone());
        }
    }
    out
}

/// Compress a chunk from the start of a file and one from its middle:
/// (bytes read, bytes compressed). Unreadable files give (0, 0).
fn sample_file(path: &Path, size: u64, buf: &mut [u8]) -> (u64, u64) {
    let Ok(mut f) = std::fs::File::open(path) else { return (0, 0) };
    let mut offsets = vec![0u64];
    if size > (CHUNK as u64) * 3 {
        offsets.push(size / 2);
    }
    let (mut i, mut o) = (0, 0);
    for off in offsets {
        if f.seek(SeekFrom::Start(off)).is_err() {
            break;
        }
        let n = read_full(&mut f, buf);
        if n == 0 {
            break;
        }
        i += n as u64;
        o += compressed_len(&buf[..n]) as u64;
    }
    (i, o)
}

fn read_full(f: &mut std::fs::File, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    n
}

/// What `data` compresses to with LZ4 (never more than the data itself:
/// a compressor stores incompressible data as is).
pub fn compressed_len(data: &[u8]) -> usize {
    lz4_flex::block::compress(data).len().min(data.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_estimate_that_crashed_or_never_began_is_over() {
        let j = start(vec![PathBuf::from("crashes")], || {});
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !j.done.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < until, "still going");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(j.result().is_none());
        crate::saver::tests::NO_THREADS.set(true);
        let j = start(vec![PathBuf::from("x")], || {});
        crate::saver::tests::NO_THREADS.set(false);
        assert!(j.is_done() && j.result().is_none());
    }

    fn g(ext: &str, bytes: u64, sample_in: u64, sample_out: u64, skipped: bool) -> Group {
        Group { ext: ext.into(), files: 1, bytes, sample_in, sample_out, skipped }
    }

    #[test]
    fn extrapolation_applies_each_types_ratio() {
        let e = extrapolate(vec![
            g("log", 1000, 100, 25, false),  // shrinks to a quarter: saves 750
            g("mp4", 5000, 0, 0, true),      // skipped: full size
            g("bin", 400, 100, 120, false),  // grew in the sample: capped at full size
            g("dat", 600, 0, 0, false),      // never sampled: assumed full size
        ]);
        assert_eq!(e.bytes, 7000);
        assert_eq!(e.compressed, 250 + 5000 + 400 + 600);
        assert_eq!(e.saved(), 750);
        assert_eq!(e.skipped_bytes, 5000);
        assert_eq!(e.sampled_bytes, 200);
        assert_eq!(e.groups[0].ext, "log");
        assert_eq!(e.top(5).len(), 1);
        assert!((e.share() - 750.0 / 7000.0).abs() < 1e-9);
        assert!(e.headline().contains("11%"));
        let empty = extrapolate(Vec::new());
        assert_eq!(empty.saved(), 0);
        assert_eq!(empty.share(), 0.0);
    }

    #[test]
    fn skips_compressed_types() {
        assert!(already_compressed("mp4") && already_compressed("jpg") && already_compressed("zip") && already_compressed("docx"));
        assert!(!already_compressed("txt") && !already_compressed("log") && !already_compressed("exe") && !already_compressed(""));
    }

    #[test]
    fn estimates_a_real_folder() {
        let d = std::env::temp_dir().join(format!("trees-compress-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        // Very compressible text, and noise that doesn't compress.
        let text: Vec<u8> = b"the same line again and again\n".iter().copied().cycle().take(300_000).collect();
        std::fs::write(d.join("a.log"), &text).unwrap();
        std::fs::write(d.join("sub/b.log"), &text).unwrap();
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let noise: Vec<u8> = (0..200_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        std::fs::write(d.join("noise.bin"), &noise).unwrap();
        std::fs::write(d.join("clip.mp4"), &text).unwrap(); // skipped by type, even though it would compress
        let job = Job { paths: vec![d.clone()], cancel: AtomicBool::new(false), done: AtomicBool::new(false), files: AtomicU64::new(0), sampled: AtomicU64::new(0), result: Mutex::new(None) };
        let e = run(&job).unwrap();
        assert_eq!(e.files, 4);
        assert_eq!(e.bytes, 300_000 * 3 + 200_000);
        assert_eq!(e.skipped_bytes, 300_000);
        let log = e.groups.iter().find(|g| g.ext == "log").unwrap();
        assert!(log.saved() > 500_000, "text should shrink a lot: {log:?}");
        let bin = e.groups.iter().find(|g| g.ext == "bin").unwrap();
        assert!(bin.saved() < 10_000, "noise shouldn't: {bin:?}");
        assert!(!e.partial);
        // Cancelled: no result.
        job.cancel.store(true, Ordering::Relaxed);
        assert!(run(&job).is_none());

        // Hunt B B4: the folder, a subfolder of it and the folder again count once.
        let est = |paths: Vec<PathBuf>| {
            let job = Job { paths, cancel: AtomicBool::new(false), done: AtomicBool::new(false), files: AtomicU64::new(0), sampled: AtomicU64::new(0), result: Mutex::new(None) };
            run(&job).unwrap()
        };
        let one = est(vec![d.clone()]);
        let spelled = PathBuf::from(d.to_string_lossy().to_uppercase()).join("sub").join("..");
        let many = est(vec![d.clone(), d.join("sub"), d.clone(), d.join("sub").join("b.log"), spelled]);
        assert_eq!((many.files, many.bytes), (one.files, one.bytes));
        assert_eq!(many.paths.len(), 5, "the estimate still names what was asked for");
        // Two separate folders both count.
        let two = est(vec![d.join("sub"), d.join("noise.bin")]);
        assert_eq!((two.files, two.bytes), (2, 500_000));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn roots_drop_repeats_and_nested_paths() {
        let d = std::env::temp_dir().join(format!("trees-compress-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::create_dir_all(d.join("ab")).unwrap();
        let r = roots(&[d.join("a/b"), d.join("a"), d.join("ab"), d.join("a")]);
        assert_eq!(r, vec![d.join("a"), d.join("ab")], "a/b is inside a; ab is not (components, not text)");
        // Paths that don't exist are kept as given (the walk marks them partial).
        assert_eq!(roots(&[d.join("missing")]), vec![d.join("missing")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_given_as_the_root_is_followed() {
        // Hunt B B6: "Nothing to compress here." for a junction the user picked.
        let d = std::env::temp_dir().join(format!("trees-compress-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("real")).unwrap();
        let text: Vec<u8> = b"compress me please\n".iter().copied().cycle().take(100_000).collect();
        std::fs::write(d.join("real/t.log"), &text).unwrap();
        let link = d.join("link");
        let ok = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(d.join("real")).output().map(|o| o.status.success()).unwrap_or(false);
        assert!(ok, "mklink /J failed");
        let est = |paths: Vec<PathBuf>| {
            let job = Job { paths, cancel: AtomicBool::new(false), done: AtomicBool::new(false), files: AtomicU64::new(0), sampled: AtomicU64::new(0), result: Mutex::new(None) };
            run(&job).unwrap()
        };
        let e = est(vec![link.clone()]);
        assert_eq!((e.files, e.bytes, e.partial), (1, 100_000, false));
        assert!(e.saved() > 50_000);
        // The junction and its target together: counted once.
        let both = est(vec![link.clone(), d.join("real")]);
        assert_eq!(both.files, 1);
        // A junction met inside the walk is still not followed.
        let inside = est(vec![d.clone()]);
        assert_eq!(inside.files, 1, "real/t.log only, not again through link");
        // Remove the junction itself, never what it points to.
        std::fs::remove_dir(&link).unwrap();
        assert!(d.join("real/t.log").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
