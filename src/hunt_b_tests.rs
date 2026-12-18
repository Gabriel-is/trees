//! Bug-hunt B repro tests (docs/findings/hunt-b.md). Throwaway: they assert
//! what *should* happen, so the ones marked `BUG` fail on 0.4.0 until fixed.
//! Run: build-turn.ps1 test --release hunt_b -- --nocapture

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::agentcopy;
use crate::space::scan::Node;
use crate::treemap::{self, Choices, FlowOpts};

fn file(name: &str, size: u64) -> Node {
    Node { name: name.into(), size, files: 1, ..Node::default() }
}

fn dir(name: &str, mut children: Vec<Node>) -> Node {
    children.sort_by(|a, b| b.size.cmp(&a.size));
    Node { name: name.into(), size: children.iter().map(|c| c.size).sum(), files: children.iter().map(|c| c.files).sum(), is_dir: true, children, ..Node::default() }
}

/// `width` children per folder, `levels` deep.
fn bushy(name: &str, width: usize, levels: usize) -> Node {
    if levels == 0 {
        return file(name, 1000);
    }
    dir(name, (0..width).map(|i| bushy(&format!("{name}-{i}"), width, levels - 1)).collect())
}

fn chain(depth: usize) -> Node {
    let mut n = file("bottom.txt", 10);
    for i in (0..depth).rev() {
        n = dir(&format!("d{i}"), vec![n]);
    }
    n
}

fn all_open(_: &[String], _: usize, _: bool) -> bool {
    true
}
fn none(_: &[String]) -> bool {
    false
}

// ---------------------------------------------------------------- agentcopy

/// BUG (MCP tree_map, Copy for agents): the JSON tree has no node budget.
/// depth 6 x top 50 (the MCP maxima) over a bushy tree is megabytes, while
/// the text half is capped at 120 lines.
#[test]
fn hunt_b_tree_map_json_is_unbounded() {
    let t = bushy("r", 20, 4); // 160k files: a modest node_modules
    let t0 = Instant::now();
    let c = agentcopy::tree_map(Path::new("F:\\x"), &t, 6, 50, false);
    let s = c.json_string();
    eprintln!("tree_map json: {} bytes in {:?}; text {} lines", s.len(), t0.elapsed(), c.text.lines().count());
    assert!(c.text.lines().count() <= 125);
    assert!(s.len() < 1_000_000, "tree_map JSON is {} bytes", s.len());
}

/// BUG: the text tree silently stops at 120 lines: no "… N more" or
/// "(cut short)" line tells the reader the tree was truncated.
#[test]
fn hunt_b_tree_map_text_truncation_is_silent() {
    let t = bushy("r", 12, 3);
    let c = agentcopy::tree_map(Path::new("F:\\x"), &t, 3, 12, false);
    let last = c.text.lines().last().unwrap_or("").to_string();
    eprintln!("last text line: {last:?}");
    assert!(c.text.contains("more") || c.text.contains("cut"), "120-line cap hit with no marker; last line {last:?}");
}

/// Names with quotes, newlines, tabs and unicode: the JSON must stay valid
/// and round-trip; the text must keep one item per line.
#[test]
fn hunt_b_odd_names_in_copies() {
    let names = ["quote\"s.txt", "new\nline.txt", "tab\there.txt", "emoji \u{1F600}.txt", "back\\slash", "", "- not a bullet\n## heading"];
    let t = dir("root", names.iter().enumerate().map(|(i, n)| file(n, 100 + i as u64)).collect());
    let c = agentcopy::tree_map(Path::new("F:\\odd \"dir\""), &t, 2, 50, false);
    let back: serde_json::Value = serde_json::from_str(&c.json_string()).unwrap();
    assert_eq!(back["data"]["tree"]["children"].as_array().unwrap().len(), names.len());
    // One line per child plus the heading and the total.
    let lines = c.text.lines().count();
    eprintln!("odd names text:\n{}", c.text);
    // Only POSIX can make such names, but trees builds for Linux/macOS too.
    assert_eq!(lines, 2 + names.len(), "a name with a newline breaks the text copy into extra lines / fake markdown");
}

/// Empty folder, zero-byte files: no NaN, no division by zero, valid JSON.
#[test]
fn hunt_b_empty_and_zero_trees() {
    let empty = dir("empty", Vec::new());
    let c = agentcopy::tree_map(Path::new("F:\\e"), &empty, 3, 10, false);
    assert!(serde_json::from_str::<serde_json::Value>(&c.json_string()).is_ok());
    assert!(!c.text.contains("NaN"));
    let zeros = dir("z", (0..5).map(|i| file(&format!("z{i}"), 0)).collect());
    for by_count in [false, true] {
        let c = agentcopy::tree_map(Path::new("F:\\z"), &zeros, 3, 10, by_count);
        assert!(!c.json_string().contains("NaN") && !c.text.contains("NaN"));
    }
}

// ---------------------------------------------------------------- treemap layout

#[test]
fn hunt_b_flow_zero_and_10k_children() {
    let ch = Choices { open: &all_open, promoted: &none, listed: &none };
    let empty = dir("empty", Vec::new());
    for v in [false, true] {
        let f = treemap::flow(&empty, &ch, &FlowOpts::new(false, v));
        assert_eq!(f.cards.len(), 1);
        assert!(f.bounds.is_finite());
        let _ = treemap::wires(&f, 0, 8.0);
        let (pan, s) = treemap::start_view(&f, eframe::egui::vec2(800.0, 600.0), 0.85);
        assert!(pan.is_finite() && s.is_finite(), "{pan:?} {s}");
    }
    let wide = dir("wide", (0..10_000).map(|i| file(&format!("f{i}"), i as u64)).collect());
    let listed = |n: &[String]| n.is_empty();
    let ch2 = Choices { open: &all_open, promoted: &none, listed: &listed };
    for v in [false, true] {
        let t0 = Instant::now();
        let f = treemap::flow(&wide, &ch2, &FlowOpts::new(false, v));
        let dt = t0.elapsed();
        let m = f.cards.iter().find(|c| c.more.is_some()).unwrap();
        assert_eq!(m.more.as_ref().unwrap().count, 10_000 - 8);
        eprintln!("10k children, vertical={v}: {} cards in {dt:?}", f.cards.len());
    }
}

/// The per-frame layout clones the name path for every child it looks at
/// (to ask `promoted`), so a folder with 200k children costs 200k Vec<String>
/// clones each frame the tree map is drawn.
#[test]
fn hunt_b_flow_cost_with_200k_children() {
    let wide = dir("wide", (0..200_000).map(|i| file(&format!("file-number-{i}"), i as u64)).collect());
    let deep_names: Vec<String> = (0..12).map(|i| format!("level{i}")).collect();
    let _ = deep_names;
    let ch = Choices { open: &all_open, promoted: &none, listed: &none };
    let t0 = Instant::now();
    for _ in 0..10 {
        let f = treemap::flow(&wide, &ch, &FlowOpts::new(false, false));
        assert!(f.cards.len() < 20);
    }
    let per = t0.elapsed() / 10;
    eprintln!("flow() over a 200k-child folder: {per:?} per frame");
    assert!(per.as_millis() < 8, "layout takes {per:?} per frame (budget ~8 ms at 120 Hz)");
}

/// A deep chain with everything open: `across`/`hang` recurse once per level
/// and clone the whole name path at each level (O(depth^2) strings). The
/// card cap (2500) bounds the depth; on a 1 MB stack (the Windows main
/// thread) it must not overflow.
#[test]
fn hunt_b_flow_deep_chain_on_a_small_stack() {
    let depth: usize = std::env::var("HUNT_B_DEPTH").ok().and_then(|v| v.parse().ok()).unwrap_or(5000);
    let t = chain(depth);
    let h = std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            let ch = Choices { open: &all_open, promoted: &none, listed: &none };
            let mut out = Vec::new();
            for v in [false, true] {
                let t0 = Instant::now();
                let f = treemap::flow(&t, &ch, &FlowOpts::new(false, v));
                out.push((v, f.cards.len(), f.capped, t0.elapsed()));
                let _ = treemap::wires(&f, t.size, 8.0);
            }
            // Drop of a 5000-deep Node is recursive too.
            drop(t);
            out
        })
        .unwrap();
    match h.join() {
        Ok(v) => eprintln!("deep chain: {v:?}"),
        Err(_) => panic!("deep chain layout panicked / overflowed"),
    }
}

#[test]
fn hunt_b_mix_counts_files_not_children() {
    // A folder with 5000 files: mix's budget of 4000 nodes stops early and
    // the dominant type is decided on a partial count, which is by design.
    let t = dir("r", (0..5000).map(|i| file(&format!("{i}.{}", if i < 2000 { "mp4" } else { "txt" }), 1)).collect());
    let m = treemap::mix(&t, 4, 4000);
    let total: u64 = m.iter().map(|x| x.1).sum();
    eprintln!("mix saw {total} of 5000");
}

// ---------------------------------------------------------------- compression estimate

fn hunt_files() -> PathBuf {
    PathBuf::from(r"F:\dev\scratch\hunt-b-files")
}

fn estimate(paths: Vec<PathBuf>) -> crate::compress::Estimate {
    let job = crate::compress::start(paths, || {});
    while !job.is_done() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    job.result().unwrap()
}

/// BUG: a folder and something inside it (or the same folder twice) are
/// counted twice. The MCP tool takes any list of paths.
#[test]
fn hunt_b_compress_double_counts_nested_paths() {
    let comp = hunt_files().join("comp");
    if !comp.exists() {
        return;
    }
    let one = estimate(vec![comp.clone()]);
    let twice = estimate(vec![comp.clone(), comp.join("sub"), comp.clone()]);
    eprintln!("one: {} files {} bytes; nested+dup: {} files {} bytes", one.files, one.bytes, twice.files, twice.bytes);
    assert_eq!(one.bytes, twice.bytes, "nested / repeated paths double count");
}

/// A junction passed directly: symlink_metadata says neither dir nor file,
/// so nothing is counted and the estimate says "Nothing to compress here."
#[test]
fn hunt_b_compress_junction_root() {
    let j = hunt_files().join("junction-to-comp");
    if !j.exists() {
        return;
    }
    let e = estimate(vec![j]);
    eprintln!("junction root: {} files, partial={}, headline={}", e.files, e.partial, e.headline());
    assert!(e.files > 0, "a junction to a folder estimates nothing");
}

#[test]
fn hunt_b_compress_odd_inputs() {
    let base = hunt_files();
    if !base.exists() {
        return;
    }
    for p in [base.join("empty"), base.join("zeros"), base.join("odd"), base.join("nope-missing"), PathBuf::from("relative-dir"), PathBuf::from("")] {
        let e = estimate(vec![p.clone()]);
        let j = agentcopy::compression(&e).json_string();
        assert!(serde_json::from_str::<serde_json::Value>(&j).is_ok());
        eprintln!("{}: files={} bytes={} partial={} -> {}", p.display(), e.files, e.bytes, e.partial, e.headline());
    }
}

/// Which step of a deep scan overflows a 1 MB stack (the Windows main
/// thread, where `trees --mcp` runs its tools)? HUNT_B_DEPTH and HUNT_B_STEP
/// pick one; each run is its own process because an overflow aborts.
#[test]
fn hunt_b_deep_steps_on_a_small_stack() {
    let Some(step) = std::env::var("HUNT_B_STEP").ok() else { return };
    let depth: usize = std::env::var("HUNT_B_DEPTH").ok().and_then(|v| v.parse().ok()).unwrap_or(200);
    let h = std::thread::Builder::new()
        .stack_size(std::env::var("HUNT_B_STACK").ok().and_then(|v| v.parse().ok()).unwrap_or(1 << 20))
        .spawn(move || {
            let t = chain(depth);
            match step.as_str() {
                "drop" => drop(t),
                "clone" => drop(t.clone()),
                "bincode" => {
                    let b = bincode::serialize(&t).unwrap();
                    let back: Node = bincode::deserialize(&b).unwrap();
                    drop(back);
                }
                "agentcopy" => {
                    let _ = agentcopy::tree_map(Path::new("F:\\x"), &t, 6, 50, false);
                }
                "scan" => {
                    let root = PathBuf::from(r"F:\dev\scratch\hunt-b-files\deep").join((0..400 - depth).map(|i| format!("d{i}")).collect::<PathBuf>());
                    let job = crate::space::scan::test_job(root);
                    let r = crate::space::scan::run(&job).unwrap();
                    eprintln!("scanned {} files", r.tree.files);
                }
                _ => {}
            }
        })
        .unwrap();
    h.join().unwrap();
    eprintln!("ok");
}

// ---------------------------------------------------------------- sharing

/// BUG S1 (High): one request with a huge Content-Length kills the process,
/// no key needed. tiny_http's EqualReader::drop does `vec![0; remaining]` to
/// throw the unread body away, so the allocation fails and Rust aborts.
/// Ignored because it takes the test process down with it:
/// `trees-<hash>.exe hunt_b_huge_content_length --ignored --nocapture`
#[test]
#[ignore]
fn hunt_b_huge_content_length_aborts_the_process() {
    use std::io::{Read, Write};
    let dir = crate::share::test_dir("hunt-b-huge");
    let store = crate::share::links::LinkStore::load(dir.join("share_links.json"));
    let hub = std::sync::Arc::new(crate::share::Hub::new(store, dir.join("Downloads"), "TESTKEY234", "Test PC"));
    let (_server, addr) = crate::share::server::serve(hub, "127.0.0.1:0".parse().unwrap()).unwrap();
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.write_all(b"GET /api/info HTTP/1.1\r\nHost: x\r\nContent-Length: 1000000000000000\r\nConnection: close\r\n\r\n").unwrap();
    let mut buf = [0u8; 64];
    let _ = s.read(&mut buf);
    eprintln!("answered: {:?}", String::from_utf8_lossy(&buf));
    drop(s);
    std::thread::sleep(std::time::Duration::from_secs(2));
    eprintln!("still alive (fixed)");
}

/// BUG S5: long names lose their extension (cut at 180 characters).
#[test]
fn hunt_b_safe_name_keeps_the_extension() {
    let long = format!("{}.mp4", "x".repeat(400));
    let s = crate::share::safe_name(&long);
    assert!(s.chars().count() <= 180);
    assert!(s.ends_with(".mp4"), "{s}");
}

/// BUG S6: bidi overrides pass through, so "photo\u{202E}gpj.exe" shows as
/// "photoexe.jpg" in the Accept prompt, the toast and Explorer.
#[test]
fn hunt_b_safe_name_drops_bidi_controls() {
    for raw in ["photo\u{202E}gpj.exe", "a\u{200F}b.txt", "x\u{2066}y.txt"] {
        let s = crate::share::safe_name(raw);
        assert!(!s.chars().any(|c| matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')), "{s:?}");
    }
}
