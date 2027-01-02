//! "Copy" and "Copy for agents": the two one-click copies every analysis
//! offers (folder insights, the tree map's panel, the space screens, search
//! results, compression estimates), and what the MCP tools answer with.
//!
//! - **Copy** is readable plain text with light markdown (a `##` heading and
//!   `-` bullets), so it pastes well into a chat, a note or an issue.
//! - **Copy for agents** is JSON in one small, stable envelope:
//!   `{"kind", "path", "generated", "trees_version", "data"}`. `kind` says
//!   what `data` holds (see the `kind` constants); `generated` is an RFC 3339
//!   local time. Fields are only ever added to `data`, never renamed.
//!
//! Lists are capped (`TEXT_ITEMS` in text, `JSON_ITEMS` in JSON) so a copy
//! stays small enough to paste; a capped list says how many it left out.

use std::path::Path;

use eframe::egui::{self, Color32, RichText};
use serde_json::{json, Value};

use crate::compress::{self, Estimate};
use crate::entries::{self, human_size, Entry};
use crate::folderinfo::{self, group, Summary};
use crate::space::scan::{Dupe, Junk, Node, ScanResult};
use crate::space::tips::Tip;

/// Envelope schema version (bump only for a breaking change).
pub const SCHEMA: u32 = 1;
/// Most items a list shows in text, and carries in JSON.
pub const TEXT_ITEMS: usize = 15;
pub const JSON_ITEMS: usize = 50;

pub mod kind {
    pub const FOLDER_SUMMARY: &str = "folder_summary";
    pub const FOLDER_TYPES: &str = "folder_types";
    pub const FOLDER_ACTIVITY: &str = "folder_activity";
    pub const FOLDER_BIGGEST: &str = "folder_biggest";
    pub const RECLAIM: &str = "reclaim";
    pub const COMPRESSION: &str = "compression_estimate";
    pub const TREE_MAP: &str = "tree_map";
    pub const TREE_BLOCK: &str = "tree_map_selection";
    pub const SPACE_SUMMARY: &str = "space_summary";
    pub const CLEANUP_TIPS: &str = "cleanup_tips";
    pub const SEARCH_RESULTS: &str = "search_results";
    pub const LABELS: &str = "labels";
}

/// One analysis, both ways.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentCopy {
    pub text: String,
    pub json: Value,
}

impl AgentCopy {
    pub fn json_string(&self) -> String {
        serde_json::to_string_pretty(&self.json).unwrap_or_default()
    }

    /// Both, for an MCP answer: the text, then the JSON.
    pub fn both(&self) -> String {
        format!("{}\n{}", self.text.trim_end(), self.json_string())
    }
}

/// Now, as RFC 3339 local time ("2026-12-08T21:32:00-06:00").
pub fn now_iso() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

/// The envelope around `data`.
pub fn envelope(kind: &str, path: Option<&Path>, data: Value) -> Value {
    envelope_at(kind, path, data, &now_iso())
}

pub fn envelope_at(kind: &str, path: Option<&Path>, data: Value, generated: &str) -> Value {
    json!({
        "kind": kind,
        "path": path.map(|p| p.display().to_string()),
        "generated": generated,
        "trees_version": env!("CARGO_PKG_VERSION"),
        "schema": SCHEMA,
        "data": data,
    })
}

fn make(kind: &str, path: Option<&Path>, text: String, data: Value) -> AgentCopy {
    AgentCopy { text, json: envelope(kind, path, data) }
}

fn heading(title: &str, path: Option<&Path>) -> String {
    match path {
        Some(p) => format!("## {title}: {}\n", tp(p)),
        None => format!("## {title}\n"),
    }
}

/// "- … 12 more" when a list was capped.
fn more_line(total: usize, shown: usize) -> String {
    if total > shown { format!("- … {} more\n", total - shown) } else { String::new() }
}

fn pct(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { (part as f64 * 1000.0 / whole as f64).round() / 10.0 }
}

fn name_of(p: &Path) -> String {
    tx(&p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string()))
}

/// A name for the text form: one line, drawn as it is. Line breaks, tabs
/// and other control characters are written as escapes (`\n`, `\t`,
/// `\u{1b}`), and so are text-direction overrides (they'd reorder the line).
/// Names that can't hold these (most on Windows) come out unchanged; the
/// JSON form always has the exact name (hunt B B13).
pub fn tx(s: &str) -> String {
    if !s.chars().any(odd_char) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if odd_char(c) => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn odd_char(c: char) -> bool {
    c.is_control() || crate::share::is_bidi_control(c) || matches!(c, '\u{2028}' | '\u{2029}' | '\u{85}')
}

/// A path for the text form (see `tx`).
fn tp(p: &Path) -> String {
    tx(&p.display().to_string())
}

// ------------------------------------------------------------ folder insights

pub fn folder_summary(path: &Path, s: &Summary) -> AgentCopy {
    let mut t = heading("Folder", Some(path));
    if s.unknown() {
        t.push_str(&format!("- {}\n", folderinfo::UNKNOWN));
        return make(kind::FOLDER_SUMMARY, Some(path), t, json!({"could_read": false}));
    }
    let at_least = if s.partial && !s.from_scan { " (at least: counted part of it)" } else { "" };
    t.push_str(&format!("- {}: {}, {} in {} folders{at_least}\n", s.kind.label(), s.size_label(), s.files_label(), group(s.dirs)));
    if let Some(u) = s.unread_label() {
        t.push_str(&format!("- At least: {u}\n"));
    }
    let types: Vec<String> = s.top_by_size(5).iter().map(|x| format!("{} {}", folderinfo::kind_label(x.kind), human_size(x.bytes))).collect();
    if !types.is_empty() {
        t.push_str(&format!("- Types: {}\n", types.join(", ")));
    }
    if s.newest > 0 {
        t.push_str(&format!("- Last change: {}\n", folderinfo::ago(s.newest, folderinfo::now_secs())));
    }
    if let Some(b) = &s.git {
        t.push_str(&format!("- Git branch: {b}\n"));
    }
    if let Some((p, b, _)) = s.biggest.first() {
        t.push_str(&format!("- Biggest: {} ({})\n", name_of(p), human_size(*b)));
    }
    let mut data = s.to_json(path);
    if let Some(o) = data.as_object_mut() {
        o.remove("path");
    }
    make(kind::FOLDER_SUMMARY, Some(path), t, data)
}

pub fn folder_types(path: &Path, s: &Summary, by_size: bool) -> AgentCopy {
    let tops = if by_size { s.top_by_size(12) } else { s.top_by_count(12) };
    let total: u64 = s.types.iter().map(|x| if by_size { x.bytes } else { x.files }).sum();
    let mut t = heading(if by_size { "What's in it, by size" } else { "What's in it, by count" }, Some(path));
    for x in tops.iter().take(8) {
        let v = if by_size { x.bytes } else { x.files };
        t.push_str(&format!("- {}: {}% ({} files, {})\n", folderinfo::kind_label(x.kind), pct(v, total), group(x.files), human_size(x.bytes)));
    }
    let data = json!({
        "measure": if by_size { "bytes" } else { "files" },
        "types": tops.iter().map(|x| json!({"type": folderinfo::kind_label(x.kind), "files": x.files, "bytes": x.bytes, "share_percent": pct(if by_size { x.bytes } else { x.files }, total)})).collect::<Vec<_>>(),
        "extensions": s.exts.iter().take(JSON_ITEMS).map(|(e, f, b)| json!({"ext": e, "files": f, "bytes": b})).collect::<Vec<_>>(),
    });
    make(kind::FOLDER_TYPES, Some(path), t, data)
}

pub fn folder_activity(path: &Path, s: &Summary) -> AgentCopy {
    let year: u32 = s.activity.iter().sum();
    let mut t = heading("Activity", Some(path));
    if s.newest > 0 {
        t.push_str(&format!("- Last change: {}\n", folderinfo::ago(s.newest, folderinfo::now_secs())));
    }
    t.push_str(&format!("- {} files changed in the last 12 months\n", group(year as u64)));
    let months: Vec<String> = s.activity.iter().map(|n| n.to_string()).collect();
    t.push_str(&format!("- Per month, oldest first: {}\n", months.join(" ")));
    let data = json!({
        "newest_unix": s.newest,
        "changed_last_12_months": year,
        "per_month_oldest_first": s.activity.to_vec(),
    });
    make(kind::FOLDER_ACTIVITY, Some(path), t, data)
}

pub fn folder_biggest(path: &Path, s: &Summary) -> AgentCopy {
    let mut t = heading("Biggest here", Some(path));
    for (p, b, d) in s.biggest.iter().take(TEXT_ITEMS) {
        t.push_str(&format!("- {}  {}{}\n", human_size(*b), name_of(p), if *d { "/" } else { "" }));
    }
    let data = json!({
        "biggest": s.biggest.iter().take(JSON_ITEMS).map(|(p, b, d)| json!({"path": p.display().to_string(), "bytes": b, "folder": d})).collect::<Vec<_>>(),
    });
    make(kind::FOLDER_BIGGEST, Some(path), t, data)
}

/// Build junk, caches and duplicates under `path`, from a space scan.
pub fn reclaim(path: &Path, junk: &[&Junk], dupes: &[&Dupe], junk_bytes: u64, dupe_bytes: u64) -> AgentCopy {
    let mut t = heading("Space you could get back", Some(path));
    if junk.is_empty() && dupes.is_empty() {
        t.push_str("- Nothing obvious: no build junk, caches or duplicates found.\n");
    }
    if junk_bytes > 0 {
        t.push_str(&format!("- {} of build junk and caches ({} folders)\n", human_size(junk_bytes), junk.len()));
        for j in junk.iter().take(8) {
            t.push_str(&format!("  - {}  {} ({})\n", human_size(j.bytes), tp(&j.path), j.reason));
        }
    }
    if dupe_bytes > 0 {
        t.push_str(&format!("- {} in likely duplicates ({} files)\n", human_size(dupe_bytes), dupes.len()));
        for d in dupes.iter().take(8) {
            t.push_str(&format!("  - {} × {} copies  {}\n", human_size(d.size), d.paths.len(), tx(&d.name)));
        }
    }
    let data = json!({
        "junk_bytes": junk_bytes,
        "junk": junk.iter().take(JSON_ITEMS).map(|j| json!({"path": j.path.display().to_string(), "kind": j.kind, "reason": j.reason, "bytes": j.bytes, "files": j.files})).collect::<Vec<_>>(),
        "duplicate_bytes": dupe_bytes,
        "duplicates": dupes.iter().take(JSON_ITEMS).map(|d| json!({"name": d.name, "size": d.size, "paths": d.paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>()})).collect::<Vec<_>>(),
    });
    make(kind::RECLAIM, Some(path), t, data)
}

// ------------------------------------------------------------ compression

pub fn compression(e: &Estimate) -> AgentCopy {
    let path = (e.paths.len() == 1).then(|| e.paths[0].as_path());
    let mut t = heading("Compression estimate", path);
    if e.paths.len() > 1 {
        t.push_str(&format!("- {} items: {}\n", e.paths.len(), e.paths.iter().take(5).map(|p| name_of(p)).collect::<Vec<_>>().join(", ")));
    }
    t.push_str(&format!("- {}\n", e.headline()));
    t.push_str(&format!("- {} files; {} already compressed (skipped); {} sampled\n", group(e.files), human_size(e.skipped_bytes), human_size(e.sampled_bytes)));
    for g in e.top(8) {
        t.push_str(&format!("  - {}: saves {} of {}\n", compress::ext_label(&g.ext), human_size(g.saved()), human_size(g.bytes)));
    }
    if e.partial {
        t.push_str("- Part of it was counted; the real saving may be bigger.\n");
    }
    t.push_str("- Estimated with a fast compressor (lz4); Windows' built-in compression usually saves somewhat less.\n");
    make(kind::COMPRESSION, path, t, e.to_json())
}

// ------------------------------------------------------------ tree map

/// The tree below `node` (at `path`): `depth` levels, the biggest `top`
/// children of each folder (the rest summed up as "more").
pub fn tree_map(path: &Path, node: &Node, depth: usize, top: usize, by_count: bool) -> AgentCopy {
    let mut t = heading("Tree map", Some(path));
    t.push_str(&format!("{} in {} files\n", human_size(node.size), group(node.files)));
    let mut lines = 0usize;
    tree_text(&mut t, node, 0, depth, top, by_count, &mut lines);
    if lines >= TREE_TEXT_LINES {
        // Say so: a reader (or an agent) mustn't think that was all of it.
        t.push_str(&format!("- … cut short at {TREE_TEXT_LINES} lines: ask for fewer levels or fewer items per folder, or open a subfolder\n"));
    }
    let mut budget = TREE_JSON_NODES;
    let tree = tree_json(node, node, depth, top, by_count, &mut budget);
    let mut data = json!({
        "measure": if by_count { "files" } else { "bytes" },
        "depth": depth,
        "top": top,
        "tree": tree,
    });
    if budget == 0 {
        data["truncated"] = json!(true);
        data["node_budget"] = json!(TREE_JSON_NODES);
    }
    make(kind::TREE_MAP, Some(path), t, data)
}

/// Text lines stop at this many, however deep the tree.
const TREE_TEXT_LINES: usize = 120;

/// Most nodes in the JSON tree (hunt B B3: depth 6 x top 50 made 47.8 MB).
/// Folders cut short carry `"truncated": true`, their rest in `more`.
pub const TREE_JSON_NODES: usize = 2000;

fn sorted_kids(n: &Node, by_count: bool) -> Vec<&Node> {
    let mut v: Vec<&Node> = n.children.iter().filter(|c| !c.unseen).collect();
    if by_count {
        v.sort_by(|a, b| b.files.cmp(&a.files));
    }
    v
}

fn tree_text(out: &mut String, n: &Node, level: usize, depth: usize, top: usize, by_count: bool, lines: &mut usize) {
    if level >= depth {
        return;
    }
    let kids = sorted_kids(n, by_count);
    let whole = if by_count { n.files } else { n.size };
    for c in kids.iter().take(top) {
        if *lines >= TREE_TEXT_LINES {
            *lines = TREE_TEXT_LINES; // marks "cut short" for the caller
            return;
        }
        *lines += 1;
        let v = if by_count { c.files } else { c.size };
        let slash = if c.is_dir && !c.aggregate { "/" } else { "" };
        out.push_str(&format!("{}- {}{slash}  {} ({}%{})\n", "  ".repeat(level), tx(&c.name), human_size(c.size), pct(v, whole), if c.is_dir { format!(", {} files", group(c.files)) } else { String::new() }));
        if c.is_dir && !c.aggregate {
            tree_text(out, c, level + 1, depth, top, by_count, lines);
        }
    }
    if kids.len() > top && *lines < TREE_TEXT_LINES {
        let rest = &kids[top..];
        out.push_str(&format!("{}- … {} more ({})\n", "  ".repeat(level), rest.len(), human_size(rest.iter().map(|c| c.size).sum())));
        *lines += 1;
    }
}

fn tree_json(n: &Node, parent: &Node, depth: usize, top: usize, by_count: bool, budget: &mut usize) -> Value {
    let whole = if by_count { parent.files } else { parent.size };
    let v = if by_count { n.files } else { n.size };
    let mut o = json!({
        "name": n.name,
        "bytes": n.size,
        "files": n.files,
        "folder": n.is_dir && !n.aggregate,
        "newest_unix": n.newest,
        "share_percent": pct(v, whole),
    });
    if n.aggregate {
        o["smaller_files_lumped"] = json!(true);
    }
    if n.denied {
        o["denied"] = json!(true);
    }
    if depth > 0 && n.is_dir && !n.children.is_empty() {
        let kids = sorted_kids(n, by_count);
        let mut out = Vec::new();
        for c in kids.iter().take(top) {
            if *budget == 0 {
                o["truncated"] = json!(true);
                break;
            }
            *budget -= 1;
            out.push(tree_json(c, n, depth - 1, top, by_count, budget));
        }
        let shown = out.len();
        o["children"] = Value::Array(out);
        if kids.len() > shown {
            let rest = &kids[shown..];
            o["more"] = json!({"count": rest.len(), "bytes": rest.iter().map(|c| c.size).sum::<u64>(), "files": rest.iter().map(|c| c.files).sum::<u64>()});
        }
    }
    o
}

/// The tree map's selected card, as the side panel shows it.
pub struct Block<'a> {
    pub path: &'a Path,
    pub size: u64,
    pub files: u64,
    pub is_dir: bool,
    pub newest: i64,
    /// Percent of its folder.
    pub share: Option<f64>,
    /// Biggest children: (name, bytes, files, folder, lumped small files).
    pub kids: &'a [(String, u64, u64, bool, bool)],
    /// Why it's reclaimable (build junk, cache...), if it is.
    pub reclaim: Option<&'a str>,
    pub dupe: bool,
}

pub fn tree_block(b: &Block) -> AgentCopy {
    let mut t = heading(if b.is_dir { "Folder" } else { "File" }, Some(b.path));
    let mut facts = vec![human_size(b.size), format!("{} file{}", group(b.files), if b.files == 1 { "" } else { "s" })];
    if let Some(s) = b.share {
        facts.push(format!("{s:.1}% of its folder"));
    }
    t.push_str(&format!("- {}\n", facts.join(", ")));
    if b.newest > 0 {
        t.push_str(&format!("- Last change: {}\n", folderinfo::ago(b.newest, folderinfo::now_secs())));
    }
    if let Some(r) = b.reclaim {
        t.push_str(&format!("- Reclaimable: {r}\n"));
    }
    if b.dupe {
        t.push_str("- Likely a duplicate (same name and size elsewhere)\n");
    }
    for k in b.kids.iter().take(TEXT_ITEMS) {
        t.push_str(&format!("  - {}  {}{}\n", human_size(k.1), tx(&k.0), if k.3 && !k.4 { "/" } else { "" }));
    }
    t.push_str(&more_line(b.kids.len(), TEXT_ITEMS));
    let data = json!({
        "bytes": b.size,
        "files": b.files,
        "folder": b.is_dir,
        "newest_unix": b.newest,
        "share_of_parent_percent": b.share,
        "reclaimable": b.reclaim,
        "likely_duplicate": b.dupe,
        "children": b.kids.iter().take(JSON_ITEMS).map(|k| json!({"name": k.0, "bytes": k.1, "files": k.2, "folder": k.3, "smaller_files_lumped": k.4})).collect::<Vec<_>>(),
    });
    make(kind::TREE_BLOCK, Some(b.path), t, data)
}

// ------------------------------------------------------------ space screens

fn space_data(r: &ScanResult) -> (String, Value) {
    let tr = &r.tree;
    let mut t = String::new();
    t.push_str(&format!("- Scanned: {} in {} files\n", human_size(tr.size), group(tr.files)));
    if let Some((cap, free)) = r.volume {
        t.push_str(&format!("- Drive: {} free of {}\n", human_size(free), human_size(cap)));
    }
    if r.unsure > 0 {
        t.push_str(&format!("- May be too high: {} files counted at full length, Windows didn't say what they take or whether they have another name\n", group(r.unsure)));
    }
    if r.names_unasked {
        t.push_str("- Hard links weren't checked: a file with more than one name counts once for each\n");
    }
    let kids: Vec<&Node> = tr.children.iter().filter(|c| !c.unseen).collect();
    if !kids.is_empty() {
        t.push_str("\nBiggest inside:\n");
        for c in kids.iter().take(10) {
            t.push_str(&format!("- {}  {}% {}{}\n", human_size(c.size), pct(c.size, tr.size), tx(&c.name), if c.is_dir && !c.aggregate { "/" } else { "" }));
        }
    }
    let mut cats: Vec<(&String, &(u64, u64))> = r.analysis.cats.iter().filter(|c| c.1 .0 > 0).collect();
    cats.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    if !cats.is_empty() {
        t.push_str("\nBy type:\n");
        for (id, (b, n)) in cats.iter().take(8) {
            t.push_str(&format!("- {}  {} ({} files)\n", human_size(*b), crate::space::view::cat_label(id), group(*n)));
        }
    }
    if !r.analysis.largest.is_empty() {
        t.push_str("\nLargest files:\n");
        for (b, p, _) in r.analysis.largest.iter().take(10) {
            t.push_str(&format!("- {}  {}\n", human_size(*b), tp(p)));
        }
    }
    let data = json!({
        "bytes": tr.size,
        "files": tr.files,
        "scanned_unix": r.started,
        "files_counted_at_full_length": r.unsure,
        "hard_links_checked": !r.names_unasked,
        "drive": r.volume.map(|(cap, free)| json!({"capacity_bytes": cap, "free_bytes": free})),
        "biggest_inside": kids.iter().take(JSON_ITEMS).map(|c| json!({"name": c.name, "bytes": c.size, "files": c.files, "folder": c.is_dir && !c.aggregate})).collect::<Vec<_>>(),
        "by_type": cats.iter().map(|(id, (b, n))| json!({"category": id, "label": crate::space::view::cat_label(id), "bytes": b, "files": n})).collect::<Vec<_>>(),
        "largest_files": r.analysis.largest.iter().take(JSON_ITEMS).map(|(b, p, c)| json!({"path": p.display().to_string(), "bytes": b, "category": c})).collect::<Vec<_>>(),
    });
    (t, data)
}

/// The space screen's summary: totals, biggest folders, types, largest files.
pub fn space_summary(r: &ScanResult) -> AgentCopy {
    let (body, data) = space_data(r);
    let t = format!("{}{body}", heading("What's using space", Some(&r.root)));
    make(kind::SPACE_SUMMARY, Some(&r.root), t, data)
}

fn tips_data(tips: &[Tip]) -> (String, Value) {
    let mut t = String::new();
    if tips.is_empty() {
        t.push_str("- Nothing obvious to clear out.\n");
    }
    for tip in tips {
        t.push_str(&format!("- {}{}: {}. {}\n", if tip.estimate { "≈ " } else { "" }, human_size(tip.bytes), tip.title, tip.detail));
        for (p, b, note) in tip.items.iter().take(5) {
            t.push_str(&format!("  - {}  {}{}\n", human_size(*b), tp(p), if note.is_empty() { String::new() } else { format!(" ({note})") }));
        }
        if tip.items.len() > 5 {
            t.push_str(&format!("  - … {} more\n", tip.items.len() - 5));
        }
    }
    let data = json!({
        "total_bytes": tips.iter().map(|x| x.bytes).sum::<u64>(),
        "tips": tips.iter().map(|tip| json!({
            "id": tip.id,
            "title": tip.title,
            "bytes": tip.bytes,
            "estimate": tip.estimate,
            "detail": tip.detail,
            "how": tip.how,
            "safe_to_recycle_as_group": tip.bulk_ok,
            "item_count": tip.items.len(),
            "items": tip.items.iter().take(JSON_ITEMS).map(|(p, b, note)| json!({"path": p.display().to_string(), "bytes": b, "note": note})).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    });
    (t, data)
}

/// The cleanup ideas ("Get space back"), biggest first.
pub fn cleanup_tips(root: &Path, tips: &[Tip]) -> AgentCopy {
    let (body, data) = tips_data(tips);
    let t = format!("{}{body}", heading("Get space back", Some(root)));
    make(kind::CLEANUP_TIPS, Some(root), t, data)
}

/// Summary and cleanup ideas together (the MCP disk_usage answer).
pub fn disk_usage(r: &ScanResult, tips: &[Tip]) -> AgentCopy {
    let (s_text, s_data) = space_data(r);
    let (t_text, t_data) = tips_data(tips);
    let t = format!("{}{s_text}\nCleanup ideas:\n{t_text}", heading("What's using space", Some(&r.root)));
    make("disk_usage", Some(&r.root), t, json!({"summary": s_data, "cleanup": t_data}))
}

// ------------------------------------------------------------ search

/// The result list of a search: `shown` are the results (in order), out of
/// `total` found; `done` false while it's still running.
pub fn search_results(query: &str, scope: Option<&Path>, shown: &[&Entry], total: usize, done: bool) -> AgentCopy {
    let bytes: u64 = shown.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
    let mut t = format!("## Search: {}\n", tx(query));
    t.push_str(&format!("- {} result{} {}{}\n", group(total as u64), if total == 1 { "" } else { "s" }, match scope { Some(p) => format!("below {}", tp(p)), None => "on every drive".into() }, if done { "" } else { " (still searching)" }));
    for e in shown.iter().take(TEXT_ITEMS * 2) {
        if e.is_dir {
            t.push_str(&format!("- {}/\n", tp(&e.path)));
        } else {
            t.push_str(&format!("- {}  {}\n", human_size(e.size), tp(&e.path)));
        }
    }
    t.push_str(&more_line(total, shown.len().min(TEXT_ITEMS * 2)));
    let data = json!({
        "query": query,
        "scope": scope.map(|p| p.display().to_string()),
        "total": total,
        "complete": done,
        "listed_bytes": bytes,
        "results": shown.iter().take(JSON_ITEMS * 4).map(|e| json!({
            "path": e.path.display().to_string(),
            "folder": e.is_dir,
            "bytes": if e.is_dir { Value::Null } else { json!(e.size) },
            "modified_unix": e.modified.and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()),
            "type": entries::type_label(e),
        })).collect::<Vec<_>>(),
    });
    make(kind::SEARCH_RESULTS, scope, t, data)
}

// ------------------------------------------------------------ the buttons

/// Which copy was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Text,
    Agent,
}

/// The consistent pair: "Copy" and "Copy for agents", small and quiet, laid
/// out left to right (put them in a right-to-left layout to right-align;
/// they come out in reading order either way).
pub fn buttons(ui: &mut egui::Ui, faint: Color32) -> Option<Which> {
    let mut out = None;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let rtl = ui.layout().prefer_right_to_left();
        let text = |ui: &mut egui::Ui| ui.add(egui::Button::new(RichText::new("Copy").small().color(faint)).frame(false)).on_hover_text("Copy as readable text").clicked();
        let agent = |ui: &mut egui::Ui| ui.add(egui::Button::new(RichText::new("Copy for agents").small().color(faint)).frame(false)).on_hover_text("Copy as JSON for Claude or another agent").clicked();
        let dot = |ui: &mut egui::Ui| ui.label(RichText::new("·").small().color(faint));
        if rtl {
            if agent(ui) {
                out = Some(Which::Agent);
            }
            dot(ui);
            if text(ui) {
                out = Some(Which::Text);
            }
        } else {
            if text(ui) {
                out = Some(Which::Text);
            }
            dot(ui);
            if agent(ui) {
                out = Some(Which::Agent);
            }
        }
    });
    out
}

/// Put one of them on the clipboard; the toast to show.
pub fn copy(ctx: &egui::Context, c: &AgentCopy, which: Which) -> &'static str {
    match which {
        Which::Text => {
            ctx.copy_text(c.text.clone());
            "Copied"
        }
        Which::Agent => {
            ctx.copy_text(c.json_string());
            "Copied for agents (JSON)"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compress::Group;
    use crate::entries::Kind;
    use crate::folderinfo::{FolderKind, TypeShare};
    use std::path::PathBuf;

    fn summary() -> Summary {
        Summary {
            bytes: 3 * 1024 * 1024,
            files: 12,
            dirs: 2,
            direct_files: 4,
            direct_dirs: 2,
            types: vec![TypeShare { kind: Kind::Video, files: 2, bytes: 2 * 1024 * 1024 }, TypeShare { kind: Kind::Document, files: 10, bytes: 1024 * 1024 }],
            kind: FolderKind::Videos,
            biggest: vec![(PathBuf::from("/x/a.mkv"), 2 * 1024 * 1024, false)],
            activity: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 3],
            ..Summary::default()
        }
    }

    fn check_envelope(c: &AgentCopy, kind: &str) {
        let j = &c.json;
        assert_eq!(j["kind"], kind);
        assert_eq!(j["trees_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(j["schema"], SCHEMA);
        let g = j["generated"].as_str().unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(g).is_ok(), "{g}");
        assert!(j["data"].is_object());
        // And it survives the trip through the clipboard.
        let back: Value = serde_json::from_str(&c.json_string()).unwrap();
        assert_eq!(&back, j);
    }

    #[test]
    fn a_folder_that_couldnt_be_read_isnt_called_empty() {
        let c = folder_summary(Path::new("/x"), &Summary { denied: true, ..Summary::default() });
        check_envelope(&c, kind::FOLDER_SUMMARY);
        assert_eq!(c.json["data"], json!({"could_read": false}));
        assert!(c.text.contains("couldn't look inside") && !c.text.contains("0 "), "{}", c.text);
        let c = folder_summary(Path::new("/x"), &Summary { unread: 3, ..summary() });
        assert_eq!((&c.json["data"]["could_read"], &c.json["data"]["folders_not_read"]), (&json!(true), &json!(3)));
        assert!(c.text.contains("At least: 3 folders in it couldn't be read"), "{}", c.text);
        let c = folder_summary(Path::new("/x"), &summary());
        assert!(!c.text.contains("At least"), "{}", c.text);
    }

    #[test]
    fn envelope_is_small_and_stable() {
        let e = envelope_at("x", Some(Path::new("/a")), json!({"n": 1}), "2026-12-08T21:00:00-06:00");
        let keys: Vec<&str> = e.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys.len(), 6);
        for k in ["kind", "path", "generated", "trees_version", "schema", "data"] {
            assert!(keys.contains(&k), "{k}");
        }
        assert_eq!(e["path"], "/a");
        assert!(envelope_at("x", None, json!({}), "t")["path"].is_null());
    }

    #[test]
    fn folder_copies_read_well_and_parse() {
        let s = summary();
        let p = Path::new("/x");
        let c = folder_summary(p, &s);
        assert!(c.text.starts_with("## Folder: /x\n"), "{}", c.text);
        assert!(c.text.contains("Videos: 3.00 MB, 12 files in 2 folders"), "{}", c.text);
        assert!(c.text.contains("Biggest: a.mkv"));
        check_envelope(&c, kind::FOLDER_SUMMARY);
        assert_eq!(c.json["data"]["files"], 12);
        assert!(c.json["data"].get("path").is_none(), "path lives in the envelope");

        let c = folder_types(p, &s, false);
        assert!(c.text.contains("- Docs: 83.3% (10 files"), "{}", c.text);
        assert_eq!(c.json["data"]["measure"], "files");
        assert_eq!(c.json["data"]["types"][0]["type"], "Docs");
        check_envelope(&c, kind::FOLDER_TYPES);

        let c = folder_activity(p, &s);
        assert!(c.text.contains("4 files changed"));
        assert_eq!(c.json["data"]["per_month_oldest_first"].as_array().unwrap().len(), 12);
        check_envelope(&c, kind::FOLDER_ACTIVITY);

        let c = folder_biggest(p, &s);
        assert!(c.text.contains("- 2.00 MB  a.mkv\n"), "{}", c.text);
        check_envelope(&c, kind::FOLDER_BIGGEST);
    }

    #[test]
    fn compression_copy() {
        let mut e = compress::extrapolate(vec![Group { ext: "log".into(), files: 3, bytes: 1000, sample_in: 1000, sample_out: 250, skipped: false }]);
        e.paths = vec![PathBuf::from("/logs")];
        let c = compression(&e);
        assert!(c.text.starts_with("## Compression estimate: /logs"));
        assert!(c.text.contains(".log: saves"), "{}", c.text);
        assert_eq!(c.json["path"], "/logs");
        assert_eq!(c.json["data"]["estimated_saved_bytes"], 750);
        check_envelope(&c, kind::COMPRESSION);
    }

    fn node(name: &str, size: u64, kids: Vec<Node>) -> Node {
        let dir = !kids.is_empty();
        Node { name: name.into(), size, files: if dir { kids.iter().map(|k| k.files).sum() } else { 1 }, is_dir: dir, aggregate: false, unseen: false, denied: false, ts_code: false, newest: 0, children: kids }
    }

    #[test]
    fn odd_names_stay_on_one_line_in_text_copies() {
        // Hunt B B13: a newline in a name (possible on Linux/macOS) split an
        // item over lines and could fake a bullet or a heading.
        let names = ["quote\"s.txt", "new\nline.txt", "tab\there.txt", "emoji \u{1F600}.txt", "back\\slash", "", "- not a bullet\n## heading", "cr\r.txt", "esc\u{1b}[31m.txt", "rlo\u{202E}gpj.exe", "ls\u{2028}x"];
        let kids: Vec<Node> = names.iter().enumerate().map(|(i, n)| node(n, 100 + i as u64, Vec::new())).collect();
        let size = kids.iter().map(|k| k.size).sum();
        let t = node("root", size, kids);
        let c = tree_map(Path::new("F:\\odd \"dir\""), &t, 2, 50, false);
        assert_eq!(c.text.lines().count(), 2 + names.len(), "{}", c.text);
        assert!(c.text.contains("new\\nline.txt") && c.text.contains("tab\\there.txt") && c.text.contains("esc\\u{1b}[31m.txt"));
        assert!(c.text.contains("rlo\\u{202e}gpj.exe"), "{}", c.text);
        assert!(!c.text.contains('\u{202E}') && !c.text.contains('\u{1b}') && !c.text.contains('\r'));
        assert!(!c.text.lines().any(|l| l.starts_with("##") && l.contains("heading")), "no fake heading");
        assert!(c.text.contains("emoji \u{1F600}.txt") && c.text.contains("quote\"s.txt"), "ordinary names are untouched");
        // The JSON keeps the exact names.
        let back: Value = serde_json::from_str(&c.json_string()).unwrap();
        let got: Vec<String> = back["data"]["tree"]["children"].as_array().unwrap().iter().map(|k| k["name"].as_str().unwrap().to_string()).collect();
        for n in names {
            assert!(got.iter().any(|g| g == n), "{n:?}");
        }
        assert_eq!(tx("plain name.txt"), "plain name.txt");
        let e = Entry { path: std::path::PathBuf::from("/x/a\nb"), name: "a\nb".into(), is_dir: false, size: 10, modified: None, created: None, hidden: false, readonly: false, is_link: false, cloud: false, ext: String::new(), kind: entries::Kind::Other };
        let s = search_results("q\nr", Some(Path::new("/x")), &[&e], 1, true);
        assert_eq!(s.text.lines().count(), 3, "{}", s.text);
    }

    /// `width` children per folder, `levels` deep (hunt B's repro shape).
    fn bushy(name: &str, width: usize, levels: usize) -> Node {
        if levels == 0 {
            return node(name, 1000, Vec::new());
        }
        let kids: Vec<Node> = (0..width).map(|i| bushy(&format!("{name}-{i}"), width, levels - 1)).collect();
        node(name, kids.iter().map(|k| k.size).sum(), kids)
    }

    #[test]
    fn tree_map_json_has_a_node_budget() {
        // Hunt B B3: depth 6 x top 50 over 160k files was 47.8 MB of JSON.
        let t = bushy("r", 20, 4);
        let c = tree_map(Path::new("/x"), &t, 6, 50, false);
        let s = c.json_string();
        assert!(s.len() < 1_000_000, "{} bytes", s.len());
        assert_eq!(c.json["data"]["truncated"], true);
        assert!(c.text.lines().count() <= 125);
        fn count(v: &Value) -> usize {
            v["children"].as_array().map(|a| a.len() + a.iter().map(count).sum::<usize>()).unwrap_or(0)
        }
        assert!(count(&c.json["data"]["tree"]) <= TREE_JSON_NODES);
        // A small tree isn't marked.
        let small = tree_map(Path::new("/x"), &bushy("r", 3, 2), 6, 50, false);
        assert!(small.json["data"].get("truncated").is_none());
    }

    #[test]
    fn tree_map_text_says_when_it_was_cut() {
        let c = tree_map(Path::new("/x"), &bushy("r", 12, 3), 3, 12, false);
        assert!(c.text.lines().last().unwrap().contains("cut short"), "{}", c.text);
        let small = tree_map(Path::new("/x"), &bushy("r", 3, 2), 3, 12, false);
        assert!(!small.text.contains("cut short"));
    }

    #[test]
    fn tree_map_caps_depth_and_width() {
        let kids: Vec<Node> = (0..12).map(|i| node(&format!("f{i}"), 100 - i, Vec::new())).collect();
        let sub = node("sub", 1000, vec![node("deep", 1000, vec![node("deeper.bin", 1000, Vec::new())])]);
        let mut all = vec![sub];
        all.extend(kids);
        let root = node("root", 1000 + (0..12).map(|i| 100 - i).sum::<u64>(), all);
        let c = tree_map(Path::new("/r"), &root, 2, 5, false);
        check_envelope(&c, kind::TREE_MAP);
        let tree = &c.json["data"]["tree"];
        assert_eq!(tree["children"].as_array().unwrap().len(), 5);
        assert_eq!(tree["more"]["count"], 8);
        // Depth 2: sub → deep, but not deeper.bin.
        assert_eq!(tree["children"][0]["children"][0]["name"], "deep");
        assert!(tree["children"][0]["children"][0].get("children").is_none());
        assert!(c.text.contains("- sub/"), "{}", c.text);
        assert!(c.text.contains("  - deep/"), "{}", c.text);
        assert!(!c.text.contains("deeper.bin"));
        assert!(c.text.contains("… 8 more"), "{}", c.text);
    }

    #[test]
    fn block_copy() {
        let kids = vec![("a".to_string(), 10u64, 1u64, false, false), ("b".to_string(), 5, 2, true, false)];
        let c = tree_block(&Block { path: Path::new("/t"), size: 15, files: 3, is_dir: true, newest: 0, share: Some(12.5), kids: &kids, reclaim: Some("npm"), dupe: false });
        assert!(c.text.contains("12.5% of its folder") && c.text.contains("Reclaimable: npm") && c.text.contains("  - 5 bytes  b/"), "{}", c.text);
        assert_eq!(c.json["data"]["children"][1]["folder"], true);
        check_envelope(&c, kind::TREE_BLOCK);
    }

    #[test]
    fn space_and_tips_copies() {
        let mut a = crate::space::scan::Analysis::default();
        a.junk.push(Junk { path: "/p/node_modules".into(), kind: "build".into(), reason: "npm".into(), bytes: 500, files: 9 });
        a.largest.push((400, PathBuf::from("/p/big.iso"), "archives".into()));
        a.cats.insert("archives".into(), (400, 1));
        let r = ScanResult {
            root: "/p".into(),
            tree: node("p", 900, vec![node("node_modules", 500, vec![node("x.js", 500, Vec::new())]), node("big.iso", 400, Vec::new())]),
            analysis: a,
            started: 0,
            seconds: 0.1,
            volume: Some((10_000, 4_000)),
            full: 0,
            read: 1,
            reused: 0,
            unsure: 2,
            names_unasked: true,
            index: Default::default(),
        };
        let c = space_summary(&r);
        assert!(c.text.contains("Drive: 3.91 KB free"), "{}", c.text);
        assert!(c.text.contains("big.iso"));
        assert!(c.text.contains("May be too high: 2"));
        assert_eq!(c.json["data"]["files_counted_at_full_length"], 2);
        assert!(c.text.contains("Hard links weren't checked"));
        assert_eq!(c.json["data"]["hard_links_checked"], false);
        assert_eq!(c.json["data"]["drive"]["free_bytes"], 4000);
        check_envelope(&c, kind::SPACE_SUMMARY);
        let tips = crate::space::tips::plan(&r.analysis, None);
        let c = cleanup_tips(&r.root, &tips);
        assert!(c.text.contains("Build junk") && c.text.contains("/p/node_modules"), "{}", c.text);
        assert_eq!(c.json["data"]["tips"][0]["id"], "build");
        check_envelope(&c, kind::CLEANUP_TIPS);
        let c = disk_usage(&r, &tips);
        assert!(c.json["data"]["summary"].is_object() && c.json["data"]["cleanup"].is_object());
    }

    #[test]
    fn search_copy_caps_the_list() {
        let es: Vec<Entry> = (0..400)
            .map(|i| Entry { path: PathBuf::from(format!("/s/f{i}.txt")), name: format!("f{i}.txt"), is_dir: false, size: 10, modified: None, created: None, hidden: false, readonly: false, is_link: false, cloud: false, ext: "txt".into(), kind: Kind::Document })
            .collect();
        let refs: Vec<&Entry> = es.iter().collect();
        let c = search_results("f type:doc", Some(Path::new("/s")), &refs, 400, true);
        assert!(c.text.starts_with("## Search: f type:doc\n- 400 results below /s\n"), "{}", c.text);
        assert!(c.text.contains("… 370 more"), "{}", c.text);
        assert_eq!(c.json["data"]["results"].as_array().unwrap().len(), JSON_ITEMS * 4);
        assert_eq!(c.json["data"]["total"], 400);
        check_envelope(&c, kind::SEARCH_RESULTS);
    }

    #[test]
    fn reclaim_copy() {
        let j = Junk { path: "/p/target".into(), kind: "build".into(), reason: "cargo".into(), bytes: 2048, files: 3 };
        let d = Dupe { name: "a.mkv".into(), size: 100, paths: vec!["/p/a.mkv".into(), "/q/a.mkv".into()] };
        let c = reclaim(Path::new("/p"), &[&j], &[&d], 2048, 100);
        assert!(c.text.contains("2.00 KB of build junk") && c.text.contains("100 bytes × 2 copies  a.mkv"), "{}", c.text);
        assert_eq!(c.json["data"]["duplicates"][0]["paths"][1], "/q/a.mkv");
        check_envelope(&c, kind::RECLAIM);
        let c = reclaim(Path::new("/p"), &[], &[], 0, 0);
        assert!(c.text.contains("Nothing obvious"));
    }
}
