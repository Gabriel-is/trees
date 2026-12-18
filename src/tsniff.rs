//! `.ts` is two things: an MPEG transport stream (a TV recording, a camera
//! clip) and a TypeScript source file. BUGS-wed #7: "All videos" listed
//! `index.d.ts` from node_modules as "TS video".
//!
//! Cheap rules first (`.d.ts`, node_modules, a folder with package.json or
//! tsconfig.json above it: code), then a look at the first bytes: a transport
//! stream has the 0x47 sync byte at the start of every 188-byte packet (192
//! for the Blu-ray / AVCHD `.m2ts` flavour, which puts a 4-byte timestamp
//! first). Answers are cached per file and per folder.
//!
//! Reading the disk never happens on the UI thread: there `kind` answers
//! from the cache or the name, and queues the file for a background look so
//! the next listing knows.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread::ThreadId;

use crate::entries::Kind;

/// Extensions that can be either (`.mts` is an AVCHD camera clip or an ES
/// module in TypeScript). `.m2ts` is only ever video and `.cts` only ever
/// TypeScript, so those aren't sniffed.
pub fn ambiguous(ext: &str) -> bool {
    matches!(ext, "ts" | "mts")
}

/// Forget answers past this many files (a drive walk can see a lot of them).
const CACHE_MAX: usize = 200_000;
const PACKET: usize = 188;

static UI_THREAD: OnceLock<ThreadId> = OnceLock::new();
static FILES: Mutex<Option<HashMap<PathBuf, Kind>>> = Mutex::new(None);
static DIRS: Mutex<Option<HashMap<PathBuf, bool>>> = Mutex::new(None);
static QUEUE: Mutex<Option<Sender<PathBuf>>> = Mutex::new(None);

/// Call once from the UI thread: from then on `kind` never reads the disk there.
pub fn mark_ui_thread() {
    let _ = UI_THREAD.set(std::thread::current().id());
}

fn on_ui_thread() -> bool {
    UI_THREAD.get().is_some_and(|t| *t == std::thread::current().id())
}

/// Video or Code for an ambiguous file (`ext` from `ambiguous`).
pub fn kind(path: &Path, name: &str) -> Kind {
    if let Some(k) = by_name(path, name) {
        return k;
    }
    if let Some(k) = FILES.lock().unwrap().as_ref().and_then(|m| m.get(path).copied()) {
        return k;
    }
    if on_ui_thread() {
        queue(path.to_path_buf());
        // Not known yet: the old answer, until the background look lands.
        return guess(name);
    }
    let k = look(path, name);
    remember(path, k);
    k
}

/// What the name and path alone say.
fn by_name(path: &Path, name: &str) -> Option<Kind> {
    let low = name.to_ascii_lowercase();
    // Type declarations: index.d.ts, foo.d.mts.
    if low.ends_with(".d.ts") || low.ends_with(".d.mts") {
        return Some(Kind::Code);
    }
    if path.components().any(|c| c.as_os_str().eq_ignore_ascii_case("node_modules")) {
        return Some(Kind::Code);
    }
    None
}

/// The answer without reading anything: the old one (video).
fn guess(_name: &str) -> Kind {
    Kind::Video
}

/// Look around the file, then read it. Not on the UI thread.
fn look(path: &Path, name: &str) -> Kind {
    // Inside a JS/TS project: code, without opening every file.
    if path.parent().is_some_and(code_tree) {
        return Kind::Code;
    }
    sniff_file(path).unwrap_or_else(|| guess(name))
}

/// Video if the first bytes are a transport stream, Code if they're
/// anything else; None if the file can't be read.
fn sniff_file(path: &Path) -> Option<Kind> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 4 * 192];
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return None,
        }
    }
    Some(if is_transport_stream(&buf[..n]) { Kind::Video } else { Kind::Code })
}

/// MPEG-TS: 0x47 at the start of each 188-byte packet (or each 192-byte
/// packet, 4 bytes in, for M2TS). At least two packets, and every packet
/// start in `head` must have it, so text that starts with "G" doesn't count.
pub fn is_transport_stream(head: &[u8]) -> bool {
    let synced = |offset: usize, stride: usize| {
        let starts: Vec<usize> = (0..4).map(|i| offset + i * stride).take_while(|&p| p < head.len()).collect();
        starts.len() >= 2 && starts.iter().all(|&p| head[p] == 0x47)
    };
    synced(0, PACKET) || synced(4, PACKET + 4)
}

/// A folder inside a JavaScript / TypeScript project: it, or a folder above
/// it, has package.json, tsconfig.json or deno.json. Cached per folder.
pub fn code_tree(dir: &Path) -> bool {
    if let Some(v) = DIRS.lock().unwrap().as_ref().and_then(|m| m.get(dir).copied()) {
        return v;
    }
    let here = ["package.json", "tsconfig.json", "deno.json"].iter().any(|f| dir.join(f).is_file());
    let v = here || dir.parent().is_some_and(code_tree);
    let mut g = DIRS.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    if m.len() > CACHE_MAX {
        m.clear();
    }
    m.insert(dir.to_path_buf(), v);
    v
}

fn remember(path: &Path, k: Kind) {
    let mut g = FILES.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    if m.len() > CACHE_MAX {
        m.clear();
    }
    m.insert(path.to_path_buf(), k);
}

/// Look at `path` on the background thread (started on first use).
fn queue(path: PathBuf) {
    let mut g = QUEUE.lock().unwrap();
    if g.is_none() {
        let (tx, rx) = channel::<PathBuf>();
        let spawned = std::thread::Builder::new().name("ts-sniff".into()).spawn(move || {
            for p in rx {
                if FILES.lock().unwrap().as_ref().is_some_and(|m| m.contains_key(&p)) {
                    continue;
                }
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                remember(&p, look(&p, &name));
            }
        });
        if spawned.is_err() {
            return;
        }
        *g = Some(tx);
    }
    if let Some(tx) = g.as_ref() {
        let _ = tx.send(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts_bytes(packets: usize, stride: usize, offset: usize) -> Vec<u8> {
        let mut v = vec![0u8; packets * stride];
        for i in 0..packets {
            v[i * stride + offset] = 0x47;
        }
        v
    }

    #[test]
    fn transport_stream_sync_bytes() {
        assert!(is_transport_stream(&ts_bytes(4, 188, 0)));
        assert!(is_transport_stream(&ts_bytes(2, 188, 0)));
        assert!(is_transport_stream(&ts_bytes(4, 192, 4)), "m2ts: timestamp first");
        assert!(!is_transport_stream(&ts_bytes(1, 188, 0)), "one packet isn't enough");
        let mut broken = ts_bytes(4, 188, 0);
        broken[376] = 0;
        assert!(!is_transport_stream(&broken));
        assert!(!is_transport_stream(b"export const x: number = 1;\n"));
        let mut g = b"Global ".repeat(200);
        g[0] = b'G';
        assert!(!is_transport_stream(&g));
        assert!(!is_transport_stream(&[]));
    }

    #[test]
    fn names_and_code_trees() {
        let d = std::env::temp_dir().join(format!("trees-tsniff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let proj = d.join("proj");
        let vids = d.join("vids");
        std::fs::create_dir_all(proj.join("src/deep")).unwrap();
        std::fs::create_dir_all(proj.join("node_modules/escape/lib")).unwrap();
        std::fs::create_dir_all(&vids).unwrap();
        std::fs::write(proj.join("package.json"), "{}").unwrap();
        std::fs::write(proj.join("src/deep/app.ts"), "export {}\n").unwrap();
        std::fs::write(proj.join("node_modules/escape/lib/index.d.ts"), "declare const x: 1;\n").unwrap();
        std::fs::write(vids.join("show.ts"), ts_bytes(4, 188, 0)).unwrap();
        std::fs::write(vids.join("clip.MTS"), ts_bytes(4, 192, 4)).unwrap();
        std::fs::write(vids.join("loose.ts"), "let a = 1;\n").unwrap();
        std::fs::write(vids.join("empty.ts"), "").unwrap();

        assert_eq!(kind(&proj.join("node_modules/escape/lib/index.d.ts"), "index.d.ts"), Kind::Code);
        assert_eq!(kind(&vids.join("types.d.ts"), "types.d.ts"), Kind::Code, "never read: the name says");
        assert_eq!(kind(&proj.join("src/deep/app.ts"), "app.ts"), Kind::Code);
        assert!(code_tree(&proj.join("src/deep")));
        assert_eq!(kind(&proj.join("src/missing.ts"), "missing.ts"), Kind::Code);
        // The rest needs a temp folder that isn't itself inside a project.
        if !code_tree(&d) {
            assert!(!code_tree(&vids));
            assert_eq!(kind(&vids.join("show.ts"), "show.ts"), Kind::Video);
            assert_eq!(kind(&vids.join("clip.MTS"), "clip.MTS"), Kind::Video);
            assert_eq!(kind(&vids.join("loose.ts"), "loose.ts"), Kind::Code, "text outside a project: still code");
            assert_eq!(kind(&vids.join("empty.ts"), "empty.ts"), Kind::Code);
            // Cached: the answer holds after the file goes.
            std::fs::remove_file(vids.join("show.ts")).unwrap();
            assert_eq!(kind(&vids.join("show.ts"), "show.ts"), Kind::Video);
            // Unreadable (gone) and not in a project: the old guess.
            assert_eq!(kind(&vids.join("missing.ts"), "missing.ts"), Kind::Video);
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
