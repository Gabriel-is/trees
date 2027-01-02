//! Where links lead, told without going there. Following one that points to
//! another computer contacts it, signs in there, and waits if it's off.

use std::path::{Component, Path, PathBuf, Prefix};

/// Windows follows no more in a row.
const MOST: usize = 63;

/// A path on another computer, as it's written. What can't be told is one.
/// A drive letter isn't, wherever it leads: the person connected it, and Windows
/// signs in there by itself.
pub fn elsewhere(p: &Path) -> bool {
    let s = p.to_string_lossy().replace('/', "\\");
    if !s.starts_with(r"\\") {
        return false;
    }
    // As Windows keeps a link's target: \\?\C:\a, \\?\Volume{...}\a, \\?\UNC\computer\a.
    match p.components().next() {
        Some(Component::Prefix(x)) => match x.kind() {
            Prefix::VerbatimDisk(_) => false,
            Prefix::Verbatim(v) => !v.to_string_lossy().to_ascii_lowercase().starts_with("volume{"),
            _ => true,
        },
        _ => true,
    }
}

/// The path names another computer, or a link on the way does. Asks the disks
/// of this PC only.
pub fn lead_away(p: &Path) -> bool {
    follow(p, MOST)
}

/// The same for many, without waiting long for a disk that's starting up. One
/// that doesn't say counts as leading away.
pub fn any_lead_away(paths: &[PathBuf], wait: std::time::Duration) -> bool {
    if paths.iter().any(|p| elsewhere(p)) {
        return true;
    }
    let drives = drives(paths, crate::shell::in_this_pc);
    let all = paths.to_vec();
    crate::dircache::ask_all(&drives, wait, move |d| all.iter().any(|p| top(p) == *d && lead_away(p))).iter().any(|a| *a != Some(false))
}

fn top(p: &Path) -> PathBuf {
    p.ancestors().last().unwrap_or(p).to_path_buf()
}

/// The drives to ask. Not a network drive: that's where the person connected it
/// to, and can be off.
fn drives(paths: &[PathBuf], here: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = paths.iter().map(|p| top(p)).filter(|d| here(d)).collect();
    v.sort();
    v.dedup();
    v
}

/// Why a link wasn't read: it may be one all the same, of a kind that isn't
/// known here or that may not be read. (A file that's only online has a mark of
/// the same sort, and isn't a link.)
fn cant_tell(p: &Path, e: &std::io::Error) -> bool {
    const NOT_A_REPARSE_POINT: i32 = 4390;
    use std::io::ErrorKind::{InvalidInput, NotFound, PermissionDenied};
    if matches!(e.kind(), NotFound | InvalidInput) || cfg!(windows) && e.raw_os_error() == Some(NOT_A_REPARSE_POINT) {
        return false;
    }
    match std::fs::symlink_metadata(p) {
        Ok(m) => m.file_type().is_symlink(),
        Err(e) => e.kind() == PermissionDenied,
    }
}

fn follow(p: &Path, left: usize) -> bool {
    if elsewhere(p) {
        return true;
    }
    let mut at = PathBuf::new();
    let mut rest = p.components();
    while let Some(c) = rest.next() {
        at.push(c);
        // Reads the link itself. Everything above it was looked at before.
        match std::fs::read_link(&at) {
            // Round in circles leads nowhere: Windows gives up after as many.
            Ok(target) => return left > 0 && follow(&at.parent().unwrap_or(&at).join(target).join(rest.as_path()), left - 1),
            Err(e) if cant_tell(&at, &e) => return true,
            Err(_) => {}
        }
    }
    false
}

/// Going from the folder `dir` to `p`, which something in it names, leads to
/// another computer. Not if `dir` is on that one itself.
///
/// Any feature that looks inside a folder to decide what to show must ask
/// before following a path it finds there: this for a path read from a file,
/// `is_one_away` for an item of the folder. Nothing else makes it ask.
pub fn leaves(dir: &Path, p: &Path) -> bool {
    let computer = |p: &Path| p.components().next().map(|c| c.as_os_str().to_ascii_lowercase());
    lead_away(p) && !(elsewhere(dir) && computer(dir) == computer(p))
}

/// `p` itself is a link that leads to another computer. What's below such a
/// link isn't: whoever is there went there. So only ask about what's in a
/// folder that was read anyway: for `p` past such a link this goes there.
pub fn is_one_away(p: &Path) -> bool {
    let t = match std::fs::read_link(p) {
        Ok(t) => t,
        Err(e) => return cant_tell(p, &e),
    };
    // Already on another computer: one that stays there is no news.
    if elsewhere(p) { elsewhere(&t) } else { lead_away(&p.parent().unwrap_or(p).join(t)) }
}

/// The rule itself, where links can be made without asking. What Windows adds
/// to it is below.
#[cfg(all(test, unix))]
mod plain_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_link_that_names_another_computer_leads_away() {
        let d = std::env::temp_dir().join(format!("trees-plainlinks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("real")).unwrap();
        // Written so that it's a whole path here too, not a name in this folder.
        symlink("//nobody/share", d.join("away")).unwrap();
        symlink("away", d.join("twice")).unwrap();
        symlink("../twice", d.join("real/up")).unwrap();
        symlink("real", d.join("here")).unwrap();
        symlink("circle", d.join("circle")).unwrap();
        for (n, leads) in [("away", true), ("away/x", true), ("twice", true), ("here/up", true), ("here", false), ("real", false), ("no", false), ("circle", false)] {
            assert_eq!(lead_away(&d.join(n)), leads, "{n}");
            assert_eq!(any_lead_away(&[d.join("real"), d.join(n)], std::time::Duration::from_secs(20)), leads, "{n}");
            assert_eq!(leaves(&d, &d.join(n)), leads, "{n}");
        }
        assert!(is_one_away(&d.join("here/up")) && !is_one_away(&d.join("here")));
        assert!(elsewhere(Path::new(r"\\nobody\share")) && !elsewhere(&d));
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(all(test, windows))]
pub mod tests {
    use super::*;
    use std::os::windows::fs::{symlink_dir, symlink_file};

    /// Nobody is there: an address kept for examples.
    const NOBODY: &str = r"\\192.0.2.1\share";

    /// Making links needs developer mode or an administrator. CI is one.
    pub fn links(name: &str) -> Option<PathBuf> {
        let d = std::env::temp_dir().join(format!("trees-links-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("real/in")).unwrap();
        std::fs::write(d.join("real/a.txt"), b"abc").unwrap();
        if let Err(e) = symlink_dir(NOBODY, d.join("away")) {
            assert!(std::env::var_os("CI").is_none(), "{e}");
            return None;
        }
        symlink_file(format!(r"{NOBODY}\a.png"), d.join("away.png")).unwrap();
        symlink_dir(d.join("away"), d.join("twice")).unwrap();
        symlink_dir("away", d.join("near name")).unwrap();
        symlink_dir(r"..\away", d.join("real/up")).unwrap();
        symlink_dir(d.join("real"), d.join("here")).unwrap();
        symlink_file(r"real\a.txt", d.join("here.txt")).unwrap();
        symlink_dir("circle", d.join("circle")).unwrap();
        Some(d)
    }

    /// A link trees can't tell is on this PC, and which would open: what shows
    /// something of `to` through it has followed it.
    pub fn unsure(link: &Path, to: &Path) -> bool {
        let made = symlink_file(format!(r"\\?\GLOBALROOT\??\{}", to.display()), link);
        assert!(made.is_ok() || std::env::var_os("CI").is_none(), "{made:?}");
        if made.is_ok() {
            assert_eq!(std::fs::read(link).unwrap(), std::fs::read(to).unwrap(), "it opens");
            assert!(is_one_away(link));
        }
        made.is_ok()
    }

    /// Turns the file into a link as WSL makes them: one that can't be read here.
    fn unknown_kind(p: &Path) {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        std::fs::write(p, b"").unwrap();
        let (tag, data) = (0xA000_001D_u32, b"\x02\0\0\0/mnt/c/a");
        let mut buf = tag.to_le_bytes().to_vec();
        buf.extend((data.len() as u32).to_le_bytes());
        buf.extend(data);
        let f = std::fs::OpenOptions::new().write(true).custom_flags(0x0220_0000).open(p).unwrap();
        #[link(name = "kernel32")]
        extern "system" {
            fn DeviceIoControl(f: *mut std::ffi::c_void, code: u32, give: *const std::ffi::c_void, len: u32, get: *mut std::ffi::c_void, room: u32, got: *mut u32, wait: *mut std::ffi::c_void) -> i32;
        }
        let mut n = 0;
        let ok = unsafe { DeviceIoControl(f.as_raw_handle() as *mut _, 0x0009_00A4, buf.as_ptr() as *const _, buf.len() as u32, std::ptr::null_mut(), 0, &mut n, std::ptr::null_mut()) };
        assert!(ok != 0, "{}", std::io::Error::last_os_error());
    }

    #[test]
    fn a_link_that_cant_be_read_counts_as_leading_away() {
        let d = std::env::temp_dir().join(format!("trees-links-kind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("odd");
        unknown_kind(&p);
        assert!(std::fs::read_link(&p).is_err());
        assert!(lead_away(&p) && lead_away(&p.join("x")) && is_one_away(&p));
        // Says something where that isn't allowed: not to an administrator.
        let shut = Path::new(r"C:\Windows\System32\config\SAM");
        if std::fs::symlink_metadata(shut).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) {
            assert!(lead_away(shut));
        }
        std::fs::write(d.join("plain"), b"").unwrap();
        assert!(!lead_away(&d.join("plain")) && !lead_away(&d.join("plain/x")) && !is_one_away(&d.join("plain")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_connected_drive_isnt_asked() {
        let all = [r"Y:\a", r"C:\b", r"C:\c\d"].map(PathBuf::from);
        assert_eq!(drives(&all, |d| d != Path::new(r"Y:\")), [PathBuf::from(r"C:\")]);
    }

    #[test]
    fn a_path_says_whose_it_is() {
        for (p, away) in [
            (r"C:\a", false), (r"Y:\a", false), (r"\a", false), ("a", false), (r"\\?\C:\a", false), (r"\\?\Volume{1}\a", false),
            (r"\\nobody\a", true), ("//nobody/a", true), (r"\\?\UNC\nobody\a", true), (r"\\?\unc\nobody\a", true), (r"\\?\GLOBALROOT\a", true), (r"\\.\a", true),
        ] {
            assert_eq!(elsewhere(Path::new(p)), away, "{p}");
        }
    }

    #[test]
    fn links_are_read_and_not_followed() {
        let Some(d) = links("read") else { return };
        let t = std::time::Instant::now();
        for (n, leads, one) in [
            ("away", true, Some(true)), (r"away\x\y", true, None), ("away.png", true, Some(true)), ("twice", true, Some(true)), ("near name", true, Some(true)),
            (r"real\up", true, Some(true)), (r"here\up\x", true, None), (r"here\up", true, Some(true)), ("here", false, Some(false)), (r"here\in", false, Some(false)),
            ("here.txt", false, Some(false)), ("real", false, Some(false)), ("not there", false, Some(false)), ("circle", false, Some(false)),
        ] {
            let p = d.join(n);
            assert_eq!((lead_away(&p), one.map(|_| is_one_away(&p))), (leads, one), "{n}");
            assert_eq!(any_lead_away(&[d.join("real"), p], std::time::Duration::from_secs(20)), leads, "{n}");
        }
        assert!(any_lead_away(&[NOBODY.into()], std::time::Duration::ZERO) && any_lead_away(&[d.clone()], std::time::Duration::ZERO), "no answer: it may");
        // Going there even once takes longer.
        assert!(t.elapsed() < std::time::Duration::from_secs(10), "{:?}", t.elapsed());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
