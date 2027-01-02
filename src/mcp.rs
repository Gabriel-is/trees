//! `trees --mcp`: an MCP server on stdin/stdout, so Claude (Claude Code,
//! Claude Desktop) or any other MCP client can use trees' fast search,
//! folder listings and the same analyses the app shows (folder summary,
//! tree map, disk usage and cleanup ideas, compression estimate, tags and
//! favourites) as tools. Register it once:
//!
//!   claude mcp add trees -- "C:\path\to\trees.exe" --mcp
//!
//! Newline-delimited JSON-RPC 2.0, as MCP's stdio transport specifies.
//! Analyses answer in `agentcopy`'s formats, the same as the app's "Copy
//! for agents". Only reads: no tool here moves, renames, deletes, tags or
//! compresses anything, the label store is opened read-only, and scans made
//! here aren't saved into trees' config folder (they'd replace the app's own
//! saved scans; hunt B B8).

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::agentcopy::AgentCopy;
use crate::entries::{self, Entry, Kind};
use crate::labels::Labels;
use crate::query::Query;
use crate::space::{scan, tips, view};

const PROTOCOL: &str = "2025-06-18";
/// Versions this server speaks; any other request gets `PROTOCOL` back.
const PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "trees is the user's file explorer. Its tools find files fast (search_files searches every drive, with filter tokens like type:video size:>1gb modified:<7d tag:name fav), list folders, and give the same analyses the app shows: folder_summary (size, types, activity, biggest items), tree_map (the size tree, a few levels deep), disk_usage (what's using space plus cleanup ideas), compression_estimate, and labels (the user's tags and favourites). Analysis tools answer with readable text followed by JSON in a stable envelope {kind, path, generated, trees_version, schema, data}; pass format \"text\" or \"json\" for just one. Every tool only reads: none moves, renames, deletes, tags or compresses anything.";

/// Most labelled files listed by the labels tool.
const LABEL_LIST: usize = 200;

/// Stack for each tool call's thread. Tools walk deep trees (scans, layouts,
/// JSON), and the main thread's 1 MB overflowed at ~175 levels (hunt B B1).
const TOOL_STACK: usize = 64 << 20;

/// How long a scan, search or estimate may run before it's stopped.
const TOOL_TIME: Duration = Duration::from_secs(90);

/// `file_info` on a folder counts at most this many items (then "at least").
const INFO_ITEMS: u64 = 400_000;
const INFO_TIME: Duration = Duration::from_secs(15);

/// How long requests already received may still take once the client has
/// closed its end.
const EOF_GRACE: Duration = Duration::from_secs(30);

pub fn serve() {
    serve_on(std::io::stdin().lock(), std::io::stdout(), EOF_GRACE, |msg, env| handle_with(msg, env));
}

/// A tool call being worked on.
struct Call {
    id: Value,
    stop: Arc<AtomicBool>,
}

fn serve_on<W: Write + Send + 'static>(input: impl BufRead, out: W, grace: Duration, tool: fn(&Value, &Env) -> Option<Value>) {
    use std::collections::HashMap;
    use std::sync::Mutex;
    let out = Arc::new(Mutex::new(out));
    let send = |out: &Mutex<W>, r: &Value| {
        let mut o = out.lock().unwrap();
        let _ = writeln!(o, "{r}");
        let _ = o.flush();
    };
    // Tool calls run on their own threads so a slow one doesn't hold up the
    // next request (even a ping), and `notifications/cancelled` can stop it.
    // A call is answered by whoever takes it off this list.
    let running: Arc<Mutex<HashMap<u64, Call>>> = Arc::default();
    let mut calls = 0u64;
    for line in input.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let msg = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => msg,
            Err(e) => {
                send(&out, &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}}));
                continue;
            }
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        if method == "notifications/cancelled" {
            if let Some(id) = msg.get("params").and_then(|p| p.get("requestId")) {
                // A cancelled request gets no answer (MCP: SHOULD NOT respond).
                running.lock().unwrap().retain(|_, c| {
                    let keep = c.id != *id;
                    if !keep {
                        c.stop.store(true, Ordering::Relaxed);
                    }
                    keep
                });
            }
            continue;
        }
        if let (Some(id), "tools/call") = (msg.get("id").cloned(), method) {
            calls += 1;
            let key = calls;
            let stop = Arc::new(AtomicBool::new(false));
            running.lock().unwrap().insert(key, Call { id: id.clone(), stop: stop.clone() });
            let (tool_out, still) = (out.clone(), running.clone());
            let spawned = std::thread::Builder::new().name("trees-mcp-tool".into()).stack_size(TOOL_STACK).spawn(move || {
                let env = Env { stop, ..Env::default() };
                let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tool(&msg, &env)))
                    .unwrap_or_else(|_| Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": "the tool failed"}})));
                // Answered before the list lets go of it, so the end below
                // never cuts an answer off.
                let mut still = still.lock().unwrap();
                if still.remove(&key).is_some() {
                    if let Some(r) = reply {
                        send(&tool_out, &r);
                    }
                }
            });
            if spawned.is_err() {
                if let Some(c) = running.lock().unwrap().remove(&key) {
                    send(&out, &json!({"jsonrpc": "2.0", "id": c.id, "error": {"code": -32603, "message": "couldn't start the tool"}}));
                }
            }
            continue;
        }
        if let Some(r) = handle(&msg) {
            send(&out, &r);
        }
    }
    // No more requests: finish the ones there are, within reason.
    let until = Instant::now() + grace;
    while Instant::now() < until && !running.lock().unwrap().is_empty() {
        std::thread::sleep(Duration::from_millis(20));
    }
    for (_, c) in running.lock().unwrap().drain() {
        c.stop.store(true, Ordering::Relaxed);
        send(&out, &json!({"jsonrpc": "2.0", "id": c.id, "error": {"code": -32603, "message": "stopped: the input was closed and this took too long"}}));
    }
}

/// One message in, at most one reply out (notifications get none).
pub fn handle(msg: &Value) -> Option<Value> {
    handle_with(msg, &Env::default())
}

fn handle_with(msg: &Value, env: &Env) -> Option<Value> {
    // One JSON-RPC object per line. A batch (an array, which MCP 2025-06-18
    // no longer allows) or anything else is answered, never ignored: a
    // client waiting on an id would hang (hunt B B10).
    if !msg.is_object() {
        return Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "invalid request: send one JSON-RPC object per line (batches aren't supported)"}}));
    }
    // A reply to something we asked: we never ask, so nothing to say.
    if msg.get("method").is_none() && (msg.get("result").is_some() || msg.get("error").is_some()) {
        return None;
    }
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    let id = id?; // a notification (initialized, cancelled...): nothing to say
    let result: Result<Value, (i64, String)> = match method {
        "initialize" => {
            // The client's version when we speak it, else ours (the spec:
            // the client then decides whether it can go on).
            let asked = params.get("protocolVersion").and_then(Value::as_str).filter(|v| PROTOCOLS.contains(v)).unwrap_or(PROTOCOL);
            Ok(json!({
                "protocolVersion": asked,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "trees", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools()})),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = match params.get("arguments") {
                None | Some(Value::Null) => Ok(json!({})),
                Some(a @ Value::Object(_)) => Ok(a.clone()),
                Some(_) => Err("arguments must be an object, like {\"path\": \"C:\\\\Users\"}".to_string()),
            };
            Ok(match args.and_then(|args| call_with(name, &args, env)) {
                Ok(text) => json!({"content": [{"type": "text", "text": text}]}),
                Err(e) => json!({"content": [{"type": "text", "text": e}], "isError": true}),
            })
        }
        _ => Err((-32601, format!("unknown method {method}"))),
    };
    Some(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, m)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": m}}),
    })
}

fn format_prop() -> Value {
    json!({"type": "string", "enum": ["both", "text", "json"], "description": "both (default): readable text then the JSON envelope; or just one"})
}

fn tools() -> Value {
    json!([
        {
            "name": "search_files",
            "description": "Find files and folders by name on every drive (or below one folder): the same search box as the app. Words must all appear in the name; * and ? are wildcards (*.mkv); \"quoted phrases\" and -word work. Filter tokens go in the query too: type:video|image|audio|doc|code|archive|app|folder, ext:mp4, size:>1gb / size:<10mb / size:1mb..5mb, modified:<7d (or changed:; ages take m = minutes, h, d, w, mo = months, y, so <30m is the last half hour and <6mo the last six months) / modified:2026 / modified:today, in:<folder name>, tag:<name>, person:<name>, fav (favourites). Or pass kind to list every video/audio/image/document. Fast: names are kept in memory after the first walk.",
            "inputSchema": {"type": "object", "properties": {
                "query": {"type": "string", "description": "Words and tokens, e.g. \"tax 2024\", \"*.pdf\" or \"type:video size:>1gb modified:<30d\""},
                "kind": {"type": "string", "enum": ["video", "audio", "image", "document", "archive", "app", "code"], "description": "Instead of (or with) query: files of this kind"},
                "folder": {"type": "string", "description": "Only below this folder (default: every drive)"},
                "limit": {"type": "integer", "description": "Most results to return (default 100, max 2000)"},
                "sort": {"type": "string", "enum": ["name", "size", "modified"], "description": "Default: size, biggest first"},
                "format": {"type": "string", "enum": ["text", "json"], "description": "text (default): one line per result; json: the search_results envelope"}
            }}
        },
        {
            "name": "folder_summary",
            "description": "Sum up one folder like trees' insights panel: total size, files and folders, the mix of file types (by size and count), extensions, what kind of folder it is (git repo, photos, videos, code...), the newest change and files changed per month, and the biggest items inside. Uses the saved space scan's exact totals when one covers the folder; otherwise walks it (large trees are counted in part and marked partial).",
            "inputSchema": {"type": "object", "properties": {
                "path": {"type": "string", "description": "A folder"},
                "format": format_prop()
            }, "required": ["path"]}
        },
        {
            "name": "tree_map",
            "description": "A folder's size tree, as trees' tree map draws it: each level's biggest children with bytes, file counts and share of their parent, folders opened `depth` levels deep, the rest of each folder summed up as \"more\". Uses a saved scan that covers the folder when there is one; otherwise scans it (a whole drive takes ~10-60 s).",
            "inputSchema": {"type": "object", "properties": {
                "path": {"type": "string"},
                "depth": {"type": "integer", "description": "Levels below the folder (default 2, max 6)"},
                "top": {"type": "integer", "description": "Children listed per folder, biggest first (default 10, max 50)"},
                "by": {"type": "string", "enum": ["size", "count"], "description": "Rank and share by bytes (default) or by file count"},
                "rescan": {"type": "boolean", "description": "Ignore the saved scan"},
                "format": format_prop()
            }, "required": ["path"]}
        },
        {
            "name": "labels",
            "description": "The user's tags and favourites (the toBe label store shared with scrub), read-only. No arguments: every tag with how many items carry it, the favourites count, and named people. tag: the files and folders with that tag. favorites: true lists the favourites. path: the tags, favourite star and people of one file or folder.",
            "inputSchema": {"type": "object", "properties": {
                "tag": {"type": "string", "description": "A tag name (exact, or the start of one)"},
                "favorites": {"type": "boolean"},
                "path": {"type": "string", "description": "A file or folder"},
                "format": format_prop()
            }}
        },
        {
            "name": "list_folder",
            "description": "What's in a folder: names, sizes, dates, folders first.",
            "inputSchema": {"type": "object", "properties": {
                "path": {"type": "string"},
                "limit": {"type": "integer", "description": "Default 300"}
            }, "required": ["path"]}
        },
        {
            "name": "file_info",
            "description": "Size, type, dates and attributes of one file or folder (folders: total size of everything inside).",
            "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}
        },
        {
            "name": "disk_usage",
            "description": "What's using space in a folder or drive, like trees' space screen: biggest subfolders, space by file type, largest files and cleanup ideas (build junk, caches, duplicates, old downloads, videos worth re-encoding). Uses trees' saved scan when there is one; otherwise scans (a whole drive takes ~10-60 s).",
            "inputSchema": {"type": "object", "properties": {
                "path": {"type": "string", "description": "Folder or drive, e.g. C:\\\\ or C:\\\\Users\\\\me"},
                "rescan": {"type": "boolean", "description": "Ignore the saved scan"},
                "format": format_prop()
            }, "required": ["path"]}
        },
        {
            "name": "compression_estimate",
            "description": "Estimate how much a folder (or files) would shrink if compressed: samples a few files per type (already-compressed types like video, jpg and zip are skipped), compresses the samples in memory and extrapolates. Reads only; changes nothing.",
            "inputSchema": {"type": "object", "properties": {
                "paths": {"type": "array", "items": {"type": "string"}, "description": "Folders and/or files"},
                "format": format_prop()
            }, "required": ["paths"]}
        },
        {
            "name": "list_drives",
            "description": "Drives with their size and free space.",
            "inputSchema": {"type": "object", "properties": {}}
        }
    ])
}

/// Where the tools look things up (tests point it at temp files).
pub struct Env {
    pub labels_db: PathBuf,
    /// Keep fresh scans for next time in the config folder. Off: the MCP
    /// server only reads (a scan made here would replace the app's own).
    pub save_scans: bool,
    /// Set when the client cancels the call (or goes away): long work stops.
    pub stop: Arc<AtomicBool>,
    /// Most time a scan, search or estimate may take.
    pub time_limit: Duration,
}

impl Default for Env {
    fn default() -> Self {
        Env { labels_db: crate::labels::db_path(), save_scans: false, stop: Arc::default(), time_limit: TOOL_TIME }
    }
}

impl Env {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Wait for `done`, at most `limit` (and not past a cancel). True if done.
    fn wait(&self, limit: Duration, done: impl Fn() -> bool) -> bool {
        let t0 = Instant::now();
        while !done() {
            if self.stopped() || t0.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    fn too_long(&self, what: &str) -> String {
        if self.stopped() {
            format!("The {what} was cancelled.")
        } else {
            format!("The {what} took longer than {} s and was stopped. Try a smaller folder or a narrower search.", self.time_limit.as_secs())
        }
    }
}

/// Scan `p` on this thread, stopped when the call is cancelled or runs past
/// the time limit (a watchdog sets the scan's cancel flag).
fn run_scan(p: &Path, env: &Env) -> Result<scan::ScanResult, String> {
    let job = Arc::new(scan::test_job(p.to_path_buf()));
    let finished = Arc::new(AtomicBool::new(false));
    {
        let (job, finished, stop, limit) = (job.clone(), finished.clone(), env.stop.clone(), env.time_limit);
        std::thread::spawn(move || {
            let t0 = Instant::now();
            while !finished.load(Ordering::Relaxed) {
                if stop.load(Ordering::Relaxed) || t0.elapsed() >= limit {
                    job.cancel.store(true, Ordering::Relaxed);
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
    }
    let r = scan::run(&job);
    finished.store(true, Ordering::Relaxed);
    r.ok_or_else(|| env.too_long("scan"))
}

/// An analysis in the format asked for (default both).
fn respond(c: &AgentCopy, a: &Value) -> String {
    match a.get("format").and_then(Value::as_str) {
        Some("text") => c.text.clone(),
        Some("json") => c.json_string(),
        _ => c.both(),
    }
}

// ---------------------------------------------------------------- arguments
//
// Hunt B B9: wrong arguments used to be swapped for defaults without a word
// (limit: -1, sort: "bogus", a folder that doesn't exist gave "0 matches").
// Now they're refused with a message saying what's wanted.

/// A string argument, or None when it's absent (or null).
fn str_arg(a: &Value, key: &str) -> Result<Option<String>, String> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

/// One of `allowed`, or None when absent.
fn enum_arg(a: &Value, key: &str, allowed: &[&str]) -> Result<Option<String>, String> {
    match str_arg(a, key)? {
        Some(v) if !allowed.contains(&v.as_str()) => Err(format!("{key} must be one of {}, not \"{v}\"", allowed.join(", "))),
        v => Ok(v),
    }
}

/// A whole number from `min` (default when absent); values past `max` are
/// held at `max`, as the tool descriptions say.
fn int_arg(a: &Value, key: &str, default: u64, min: u64, max: u64) -> Result<usize, String> {
    let v = match a.get(key) {
        None | Some(Value::Null) => return Ok(default as usize),
        Some(v) => v,
    };
    let n = v.as_u64().or_else(|| v.as_f64().filter(|f| f.fract() == 0.0 && *f >= 0.0).map(|f| f as u64));
    match n {
        Some(n) if n >= min => Ok(n.min(max) as usize),
        _ => Err(format!("{key} must be a whole number from {min} to {max}")),
    }
}

fn bool_arg(a: &Value, key: &str) -> Result<bool, String> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("{key} must be true or false")),
    }
}

/// A full path (`C:\...`, `\\server\share\...`). Relative paths are refused: they'd
/// be read against this process's working folder, which the caller can't know.
fn full_path(raw: &str, key: &str) -> Result<PathBuf, String> {
    let p = PathBuf::from(raw.trim());
    if raw.trim().is_empty() {
        return Err(format!("{key} is empty"));
    }
    if !p.is_absolute() {
        return Err(format!("{key} must be a full path (like C:\\Users\\me\\Videos), not \"{raw}\""));
    }
    Ok(p)
}

fn path_arg(a: &Value, key: &str) -> Result<PathBuf, String> {
    let raw = str_arg(a, key)?.ok_or_else(|| format!("{key} is required"))?;
    full_path(&raw, key)
}

/// A folder argument that must exist and be a folder.
fn folder_arg(a: &Value, key: &str) -> Result<Option<PathBuf>, String> {
    let Some(raw) = str_arg(a, key)? else { return Ok(None) };
    let p = full_path(&raw, key)?;
    match std::fs::metadata(&p) {
        Ok(m) if m.is_dir() => Ok(Some(p)),
        Ok(_) => Err(format!("{} is a file, not a folder", p.display())),
        Err(e) => Err(format!("{} can't be opened: {e}", p.display())),
    }
}

const FORMATS: &[&str] = &["both", "text", "json"];

/// The files each tag:, person: and fav token stands for, from the label
/// store (read-only), and the same for the left-out ones (`-tag:`...).
/// None when the query names none.
#[allow(clippy::type_complexity)]
fn label_sets(q: &Query, env: &Env) -> Result<Option<(Vec<crate::search::LabelSet>, Vec<crate::search::LabelSet>)>, String> {
    if !q.needs_labels() {
        return Ok(None);
    }
    let db = Labels::open_read_only(&env.labels_db).map_err(|e| format!("Can't read the labels store: {e:#}"))?;
    Ok(Some((label_sets_for(db.as_ref(), &q.tags, &q.people, q.fav), label_sets_for(db.as_ref(), &q.not_tags, &q.not_people, q.not_fav))))
}

fn label_sets_for(db: Option<&Labels>, tags: &[String], people: &[String], fav: bool) -> Vec<crate::search::LabelSet> {
    let set = |v: Vec<PathBuf>| -> crate::search::LabelSet { Arc::new(v.into_iter().collect()) };
    let mut sets = Vec::new();
    for t in tags {
        sets.push(set(db.and_then(|d| d.find_tag(t).map(|tag| d.files_with_tag(tag.id))).unwrap_or_default()));
    }
    for p in people {
        let found = db.and_then(|d| d.find_people(p).ok()).and_then(|v| v.into_iter().next());
        sets.push(set(match (db, found) {
            (Some(d), Some(person)) => d.files_with_person(person.id),
            _ => Vec::new(),
        }));
    }
    if fav {
        sets.push(set(db.map(Labels::favorite_files).unwrap_or_default()));
    }
    sets
}

/// The label store, read-only: tags, favourites, people.
fn labels_report(a: &Value, env: &Env) -> Result<AgentCopy, String> {
    use crate::agentcopy::{envelope, kind};
    let db = Labels::open_read_only(&env.labels_db).map_err(|e| format!("Can't read the labels store: {e:#}"))?;
    let Some(db) = db else {
        return Ok(AgentCopy { text: "## Labels\n- No labels yet: nothing has been tagged or starred in trees or scrub.\n".into(), json: envelope(kind::LABELS, None, json!({"tags": [], "favorites": 0, "people": []})) });
    };
    let list = |title: String, files: Vec<PathBuf>, what: Value| -> AgentCopy {
        let mut t = format!("## {title}\n- {} item{}\n", files.len(), if files.len() == 1 { "" } else { "s" });
        for f in files.iter().take(LABEL_LIST) {
            t.push_str(&format!("- {}{}\n", crate::agentcopy::tx(&f.display().to_string()), if f.is_dir() { "/" } else { "" }));
        }
        if files.len() > LABEL_LIST {
            t.push_str(&format!("- … {} more\n", files.len() - LABEL_LIST));
        }
        let mut data = what;
        data["count"] = json!(files.len());
        data["items"] = json!(files.iter().take(LABEL_LIST).map(|f| json!({"path": f.display().to_string(), "folder": f.is_dir()})).collect::<Vec<_>>());
        AgentCopy { text: t, json: envelope(kind::LABELS, None, data) }
    };
    if let Some(tag) = a.get("tag").and_then(Value::as_str) {
        let Some(found) = db.find_tag(tag) else {
            let names: Vec<String> = db.tags().unwrap_or_default().into_iter().map(|t| t.name).collect();
            return Err(format!("No tag called \"{tag}\". Tags: {}", if names.is_empty() { "(none yet)".into() } else { names.join(", ") }));
        };
        return Ok(list(format!("Tag: {}", found.name), db.files_with_tag(found.id), json!({"tag": found.name})));
    }
    if a.get("favorites").and_then(Value::as_bool) == Some(true) {
        return Ok(list("Favourites".into(), db.favorite_files(), json!({"favorites": true})));
    }
    if let Some(p) = a.get("path").and_then(Value::as_str) {
        let p = PathBuf::from(p);
        if !p.exists() {
            return Err(format!("{} doesn't exist.", p.display()));
        }
        let (tags, fav, people) = if p.is_dir() {
            (db.path_tags_of(&p).unwrap_or_default(), false, Vec::new())
        } else {
            match db.hash_for(&p) {
                Ok(h) => (db.tags_of(&h).unwrap_or_default(), db.is_favorite(&h).unwrap_or(false), db.people_in(&h).unwrap_or_default()),
                Err(e) => return Err(format!("Can't read {}: {e:#}", p.display())),
            }
        };
        let names: Vec<String> = tags.iter().map(|t| t.name.clone()).collect();
        let mut t = format!("## Labels: {}\n", crate::agentcopy::tx(&p.display().to_string()));
        t.push_str(&format!("- Tags: {}\n", if names.is_empty() { "none".into() } else { names.join(", ") }));
        if !p.is_dir() {
            t.push_str(&format!("- Favourite: {}\n", if fav { "yes" } else { "no" }));
            if !people.is_empty() {
                t.push_str(&format!("- People: {}\n", people.join(", ")));
            }
        }
        return Ok(AgentCopy { text: t, json: envelope(kind::LABELS, Some(&p), json!({"tags": names, "favorite": fav, "people": people})) });
    }
    // Everything at a glance.
    let tags = db.tag_counts().unwrap_or_default();
    let favs = db.favorite_count().unwrap_or(0);
    let people = db.people_counts().unwrap_or_default();
    let mut t = "## Labels\n".to_string();
    t.push_str(&format!("- {} favourite{}\n", favs, if favs == 1 { "" } else { "s" }));
    t.push_str(&format!("- Tags: {}\n", if tags.is_empty() { "none yet".into() } else { tags.iter().map(|(t, n)| format!("{} ({n})", t.name)).collect::<Vec<_>>().join(", ") }));
    if !people.is_empty() {
        t.push_str(&format!("- People: {}\n", people.iter().map(|(_, n, c)| format!("{n} ({c})")).collect::<Vec<_>>().join(", ")));
    }
    let data = json!({
        "favorites": favs,
        "tags": tags.iter().map(|(t, n)| json!({"name": t.name, "items": n, "color": t.color})).collect::<Vec<_>>(),
        "people": people.iter().map(|(_, n, c)| json!({"name": n, "files": c})).collect::<Vec<_>>(),
    });
    Ok(AgentCopy { text: t, json: envelope(kind::LABELS, None, data) })
}

/// A scan holding `p`: a saved one unless `rescan`, else a fresh scan (saved
/// for next time). With the names from its root down to `p`.
fn scan_for(p: &Path, rescan: bool, env: &Env) -> Result<(scan::ScanResult, Vec<String>), String> {
    if !p.is_dir() {
        return Err(format!("{} isn't a folder.", p.display()));
    }
    if !rescan {
        if let Some(found) = view::load_scan_covering(p) {
            return Ok(found);
        }
    }
    let r = run_scan(p, env)?;
    if env.save_scans {
        let _ = view::save_scan(&r);
    }
    Ok((r, Vec::new()))
}

pub fn call_with(name: &str, a: &Value, env: &Env) -> Result<String, String> {
    let s = |k: &str| a.get(k).and_then(Value::as_str).map(str::to_string);
    enum_arg(a, "format", FORMATS)?;
    match name {
        "search_files" => {
            let query = str_arg(a, "query")?.unwrap_or_default();
            let kind_name = str_arg(a, "kind")?;
            let kind = kind_name.as_deref().map(parse_kind).transpose()?;
            if query.trim().is_empty() && kind.is_none() {
                return Err("Give a query, a kind, or both.".into());
            }
            let limit = int_arg(a, "limit", 100, 1, 2000)?;
            let sort = enum_arg(a, "sort", &["name", "size", "modified"])?;
            let folder = folder_arg(a, "folder")?;
            let roots = crate::shell::search_roots(&crate::shell::drives());
            let m = match (kind, query.trim().is_empty()) {
                (Some(k), true) => crate::search::Matcher::of_kind(k),
                _ => {
                    // kind + query (hunt B B5): the kind becomes a type: token so
                    // the query's own filter tokens (size:, modified:, in:...) count.
                    let text = match &kind {
                        Some(_) => format!("type:{} {query}", kind_name.as_deref().unwrap_or_default()),
                        None => query.clone(),
                    };
                    let q = Query::parse(&text, crate::folderinfo::now_secs());
                    match label_sets(&q, env)? {
                        Some((sets, not_sets)) => crate::search::Matcher::from_query(q).with_labels(sets).without_labels(not_sets),
                        None => crate::search::Matcher::from_query(q),
                    }
                }
            };
            let (tx, rx) = std::sync::mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            let p = crate::search::start_with(m, folder.clone(), &roots, tx, cancel.clone(), eframe::egui::Context::default());
            let t0 = Instant::now();
            let finished = env.wait(env.time_limit, || p.done.load(Ordering::Acquire));
            // Done or not, the search stops here (it used to run on unseen).
            cancel.store(true, Ordering::Relaxed);
            if env.stopped() {
                return Err(env.too_long("search"));
            }
            let mut found: Vec<Entry> = rx.try_iter().flatten().collect();
            match sort.as_deref() {
                Some("name") => found.sort_by(|x, y| entries::natural_cmp(&x.name, &y.name)),
                Some("modified") => found.sort_by(|x, y| y.modified.cmp(&x.modified)),
                _ => found.sort_by(|x, y| y.size.cmp(&x.size)),
            }
            let total = found.len();
            if s("format").as_deref() == Some("json") {
                let shown: Vec<&Entry> = found.iter().take(limit).collect();
                return Ok(crate::agentcopy::search_results(&query, folder.as_deref(), &shown, total, !p.capped.load(Ordering::Relaxed)).json_string());
            }
            let bytes: u64 = found.iter().map(|e| e.size).sum();
            let mut out = format!(
                "{total} match{} ({}) in {:.1} s, {} items looked at{}.\n",
                if total == 1 { "" } else { "es" },
                entries::human_size(bytes),
                t0.elapsed().as_secs_f64(),
                p.scanned.load(Ordering::Relaxed),
                if p.capped.load(Ordering::Relaxed) {
                    "; stopped early (too many matches)".to_string()
                } else if !finished {
                    format!("; stopped after {} s, so there may be more", env.time_limit.as_secs())
                } else {
                    String::new()
                }
            );
            for e in found.iter().take(limit) {
                out.push_str(&line(e, true));
            }
            if total > limit {
                out.push_str(&format!("… {} more (raise limit or narrow the search)\n", total - limit));
            }
            Ok(out)
        }
        "list_folder" => {
            let p = path_arg(a, "path")?;
            // Capped like search (hunt B B11: a huge folder made a reply of tens of MB).
            let limit = int_arg(a, "limit", 300, 1, 5000)?;
            let mut v = entries::list_dir(&p).map_err(|e| format!("Can't read {}: {e}", p.display()))?;
            v.sort_by(|x, y| y.is_dir.cmp(&x.is_dir).then(entries::natural_cmp(&x.name, &y.name)));
            let mut out = format!("{} ({} items)\n", p.display(), v.len());
            for e in v.iter().take(limit) {
                out.push_str(&line(e, false));
            }
            if v.len() > limit {
                out.push_str(&format!("… {} more\n", v.len() - limit));
            }
            Ok(out)
        }
        "file_info" => {
            let p = path_arg(a, "path")?;
            let e = Entry::from_path(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            let mut out = format!("{}\ntype: {}\n", p.display(), entries::type_label(&e));
            if e.is_dir {
                // Bounded (hunt B B2: a 52k-file folder took 51 s and blocked every later call).
                let (bytes, files, whole) = dir_size(&p, INFO_ITEMS, INFO_TIME.min(env.time_limit), &env.stop);
                let at_least = if whole { "" } else { "at least " };
                out.push_str(&format!("size: {at_least}{} in {at_least}{files} files{}\n", entries::human_size(bytes), if whole { "" } else { " (counting stopped early; folder_summary or disk_usage give the full picture)" }));
            } else {
                out.push_str(&format!("size: {} ({} bytes)\n", entries::human_size(e.size), e.size));
            }
            out.push_str(&format!("modified: {}\ncreated: {}\n", entries::full_time(e.modified), entries::full_time(e.created)));
            if e.hidden || e.readonly || e.is_link {
                out.push_str(&format!("attributes:{}{}{}\n", if e.hidden { " hidden" } else { "" }, if e.readonly { " read-only" } else { "" }, if e.is_link { " link" } else { "" }));
            }
            Ok(out)
        }
        "compression_estimate" => {
            let paths: Vec<PathBuf> = match a.get("paths") {
                None | Some(Value::Null) => return Err("paths is required".into()),
                Some(Value::Array(v)) => v.iter().map(|p| p.as_str().ok_or_else(|| "paths must be a list of full paths".to_string()).and_then(|p| full_path(p, "paths"))).collect::<Result<_, _>>()?,
                Some(Value::String(p)) => vec![full_path(p, "paths")?],
                Some(_) => return Err("paths must be a list of full paths".into()),
            };
            if paths.is_empty() {
                return Err("paths is required".into());
            }
            let job = crate::compress::start(paths, || {});
            if !env.wait(env.time_limit, || job.is_done()) {
                // Stop the estimate too, instead of leaving it walking.
                job.cancel.store(true, Ordering::Relaxed);
                return Err(env.too_long("estimate"));
            }
            let e = job.result().ok_or("The estimate didn't finish.")?;
            Ok(respond(&crate::agentcopy::compression(&e), a))
        }
        "disk_usage" => {
            let p = path_arg(a, "path")?;
            let rescan = bool_arg(a, "rescan")?;
            let r = match (!rescan).then(|| view::load_scan(&p)).flatten() {
                Some(r) => r,
                None => {
                    let r = run_scan(&p, env)?;
                    if env.save_scans {
                        let _ = view::save_scan(&r);
                    }
                    r
                }
            };
            let tips = tips::plan(&r.analysis, None);
            Ok(respond(&crate::agentcopy::disk_usage(&r, &tips), a))
        }
        "folder_summary" => {
            let p = path_arg(a, "path")?;
            if !p.is_dir() {
                return Err(format!("{} isn't a folder.", p.display()));
            }
            let mut sum = crate::folderinfo::summarize(&p, &env.stop, 400_000, 20_000).ok_or_else(|| format!("Can't read {}.", p.display()))?;
            if let Some((r, names)) = view::load_scan_covering(&p) {
                if let Some(n) = r.tree.at(&names).filter(|n| !n.denied) {
                    crate::folderinfo::merge_scan(&mut sum, &crate::folderinfo::ScanFacts::from_node(&p, n));
                }
            }
            Ok(respond(&crate::agentcopy::folder_summary(&p, &sum), a))
        }
        "tree_map" => {
            let p = path_arg(a, "path")?;
            // 0 is taken as 1 (the least there is).
            let depth = int_arg(a, "depth", 2, 0, 6)?.max(1);
            let top = int_arg(a, "top", 10, 0, 50)?.max(1);
            let by_count = enum_arg(a, "by", &["size", "count"])?.as_deref() == Some("count");
            let (r, names) = scan_for(&p, bool_arg(a, "rescan")?, env)?;
            let node = r.tree.at(&names).ok_or("That folder isn't in the scan.")?;
            Ok(respond(&crate::agentcopy::tree_map(&p, node, depth, top, by_count), a))
        }
        "labels" => {
            str_arg(a, "tag")?;
            bool_arg(a, "favorites")?;
            if str_arg(a, "path")?.is_some() {
                path_arg(a, "path")?;
            }
            Ok(respond(&labels_report(a, env)?, a))
        }
        "list_drives" => {
            let mut out = String::new();
            for d in crate::shell::drives() {
                out.push_str(&format!("{}  {}  {}{}\n", d.mount.display(), d.label, d.space_text(), d.share.map(|s| format!("  {s}")).unwrap_or_default()));
            }
            Ok(out)
        }
        _ => Err(format!("Unknown tool {name}")),
    }
}

fn parse_kind(k: &str) -> Result<Kind, String> {
    Ok(match k {
        "video" => Kind::Video,
        "audio" => Kind::Audio,
        "image" => Kind::Image,
        "document" => Kind::Document,
        "archive" => Kind::Archive,
        "app" => Kind::App,
        "code" => Kind::Code,
        _ => return Err(format!("Unknown kind {k}")),
    })
}

fn line(e: &Entry, full: bool) -> String {
    // One line per item, whatever the name holds (hunt B B13).
    let name = crate::agentcopy::tx(&if full { e.path.display().to_string() } else { e.name.clone() });
    if e.is_dir {
        format!("[dir]  {name}{}\n", if full { "" } else { "/" })
    } else {
        format!("{:>9}  {}  {name}\n", entries::human_size(e.size), entries::human_time(e.modified))
    }
}

/// Bytes and files below `p`, counting at most `max_items` items for at
/// most `limit` (and not past a cancel). The bool says it saw everything.
fn dir_size(p: &Path, max_items: u64, limit: Duration, stop: &AtomicBool) -> (u64, u64, bool) {
    let t0 = Instant::now();
    let mut stack = vec![p.to_path_buf()];
    let (mut bytes, mut files, mut seen) = (0, 0, 0u64);
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for de in rd.flatten() {
            seen += 1;
            if seen % 256 == 0 && (seen >= max_items || t0.elapsed() >= limit || stop.load(Ordering::Relaxed)) {
                return (bytes, files, false);
            }
            let Ok(ft) = de.file_type() else { continue };
            if ft.is_symlink() {
                continue; // links and junctions aren't files here (hunt B B7) and aren't followed
            }
            if ft.is_dir() {
                stack.push(de.path());
            } else if let Ok(m) = de.metadata() {
                bytes += m.len();
                files += 1;
            }
        }
    }
    (bytes, files, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_and_tool_list() {
        let r = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}})).unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(r["result"]["serverInfo"]["name"], "trees");
        assert!(handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none());
        let r = handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
        let names: Vec<_> = r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        assert!(names.contains(&"search_files".to_string()) && names.contains(&"disk_usage".to_string()));
        let r = handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "nope"})).unwrap();
        assert_eq!(r["error"]["code"], -32601);
    }

    /// What a test server wrote.
    #[derive(Clone, Default)]
    struct Out(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for Out {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Runs the server over `lines`, then end of input. Calls take
    /// `arguments.ms`; the answers by id.
    fn serve_lines(lines: &[Value], grace: Duration) -> std::collections::BTreeMap<i64, Value> {
        fn slow(msg: &Value, env: &Env) -> Option<Value> {
            let ms = msg["params"]["arguments"]["ms"].as_u64().expect("a number");
            env.wait(Duration::from_millis(ms), || false);
            Some(json!({"jsonrpc": "2.0", "id": msg["id"], "result": ms}))
        }
        let input: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let out = Out::default();
        serve_on(input.as_bytes(), out.clone(), grace, slow);
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        let answers: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let by_id: std::collections::BTreeMap<i64, Value> = answers.iter().map(|a| (a["id"].as_i64().unwrap(), a.clone())).collect();
        assert_eq!(by_id.len(), answers.len(), "one answer each: {text}");
        by_id
    }

    #[test]
    fn requests_already_received_are_answered_after_the_input_closes() {
        let call = |id: i64, ms: Value| json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"arguments": {"ms": ms}}});
        let cancel = json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 3}});
        let ping = json!({"jsonrpc": "2.0", "id": 4, "method": "ping"});
        let t0 = Instant::now();
        let got = serve_lines(&[call(1, json!(400)), call(2, json!(10)), call(3, json!(60_000)), cancel, ping, call(5, json!("x"))], Duration::from_secs(20));
        assert!(t0.elapsed() < Duration::from_secs(10), "it doesn't wait for a cancelled one");
        assert_eq!(got.keys().copied().collect::<Vec<_>>(), [1, 2, 4, 5]);
        assert_eq!((&got[&1]["result"], &got[&2]["result"]), (&json!(400), &json!(10)));
        assert_eq!(got[&5]["error"]["code"], -32603, "a tool that fails still answers");
        // But not forever.
        let t0 = Instant::now();
        let got = serve_lines(&[call(1, json!(60_000)), call(2, json!(10))], Duration::from_millis(500));
        assert!(t0.elapsed() < Duration::from_secs(10));
        assert_eq!(got[&2]["result"], 10);
        assert!(got[&1]["error"]["message"].as_str().unwrap().contains("took too long"));
    }

    #[test]
    fn tools_answer() {
        let d = std::env::temp_dir().join(format!("trees-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/report 2024.pdf"), vec![0u8; 2048]).unwrap();
        let call = |name: &str, args: Value| handle(&json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": name, "arguments": args}})).unwrap();
        let r = call("list_folder", json!({"path": d.join("sub")}));
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("report 2024.pdf"));
        let r = call("search_files", json!({"query": "report 2024", "folder": d}));
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("1 match"), "{text}");
        let r = call("file_info", json!({"path": d.join("sub")}));
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("1 files"));
        let r = call("search_files", json!({"query": "type:doc size:>1kb", "folder": d}));
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().starts_with("1 match"));
        let r = call("compression_estimate", json!({"paths": [d.join("sub")]}));
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("could be saved") && text.contains("estimated_saved_bytes"), "{text}");
        let r = call("list_folder", json!({}));
        assert_eq!(r["result"]["isError"], true);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("trees-mcp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // Long names: CI's temp folder is an 8.3 short path (RUNNER~1).
        crate::labels::real_path(&d).unwrap_or(d)
    }

    /// The JSON envelope at the end of a "both" answer.
    fn envelope_of(text: &str) -> Value {
        let at = text.find("\n{").expect("json after the text");
        serde_json::from_str(&text[at + 1..]).unwrap()
    }

    #[test]
    fn new_tools_are_listed_and_read_only() {
        let r = handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
        let tools = r["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        for n in ["folder_summary", "tree_map", "labels", "compression_estimate", "search_files", "disk_usage"] {
            assert!(names.contains(&n), "{n} missing");
        }
        // Nothing that sounds like it changes files.
        for n in &names {
            assert!(!["delete", "move", "rename", "write", "tag_", "compress_"].iter().any(|bad| n.contains(bad)), "{n}");
        }
        let r = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})).unwrap();
        assert!(r["result"]["instructions"].as_str().unwrap().contains("only reads"));
    }

    #[test]
    fn folder_summary_and_tree_map() {
        let d = temp("analysis");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::write(d.join("a/b/movie.mkv"), vec![1u8; 9000]).unwrap();
        std::fs::write(d.join("a/notes.txt"), vec![b'x'; 3000]).unwrap();
        std::fs::write(d.join("top.log"), vec![b'l'; 1000]).unwrap();
        let call = |name: &str, args: Value| handle(&json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": name, "arguments": args}})).unwrap();

        let r = call("folder_summary", json!({"path": d}));
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("## Folder: "), "{text}");
        let j = envelope_of(text);
        assert_eq!(j["kind"], "folder_summary");
        assert_eq!(j["data"]["files"], 3);
        assert_eq!(j["data"]["bytes"], 13000);
        // Just the JSON.
        let r = call("folder_summary", json!({"path": d, "format": "json"}));
        let j: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(j["trees_version"], env!("CARGO_PKG_VERSION"));

        // Tree maps scan the folder; nothing is saved to the user's config.
        let env = Env { labels_db: d.join("no-labels.db"), save_scans: false, ..Env::default() };
        let out = call_with("tree_map", &json!({"path": d, "depth": 1, "format": "json", "rescan": true}), &env).unwrap();
        let j: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(j["kind"], "tree_map");
        let tree = &j["data"]["tree"];
        // Scans count space used on disk: exact on Windows, whole blocks elsewhere.
        #[cfg(windows)]
        assert_eq!(tree["bytes"], 13000);
        #[cfg(not(windows))]
        assert!(tree["bytes"].as_u64().unwrap() >= 13000, "{tree}");
        assert_eq!(tree["children"][0]["name"], "a", "{tree}");
        assert!(tree["children"][0].get("children").is_none(), "depth 1 stops there");
        let text = call_with("tree_map", &json!({"path": d, "depth": 3, "format": "text", "rescan": true}), &env).unwrap();
        assert!(text.contains("    - movie.mkv"), "{text}");
        assert!(call_with("tree_map", &json!({"path": d.join("top.log")}), &env).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn labels_tool_and_tag_search() {
        let d = temp("labels");
        let files = d.join("files");
        std::fs::create_dir_all(files.join("trip")).unwrap();
        std::fs::write(files.join("trip/beach.jpg"), b"sand").unwrap();
        std::fs::write(files.join("other.jpg"), b"rain").unwrap();
        let db_path = d.join("labels.db");
        {
            let db = Labels::open_at(&db_path).unwrap();
            let t = db.ensure_tag("Holiday").unwrap();
            db.set_path_tag(&files.join("trip"), t, true).unwrap();
            let h = db.hash_for(&files.join("other.jpg")).unwrap();
            db.set_favorite(&h, true).unwrap();
        }
        let env = Env { labels_db: db_path.clone(), save_scans: false, ..Env::default() };
        let out = call_with("labels", &json!({}), &env).unwrap();
        assert!(out.contains("Holiday (1)") && out.contains("1 favourite"), "{out}");
        let out = call_with("labels", &json!({"tag": "holi", "format": "json"}), &env).unwrap();
        let j: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(j["kind"], "labels");
        assert_eq!(j["data"]["count"], 1);
        assert!(call_with("labels", &json!({"tag": "nope"}), &env).unwrap_err().contains("Holiday"));
        let out = call_with("labels", &json!({"favorites": true, "format": "text"}), &env).unwrap();
        assert!(out.contains("other.jpg"), "{out}");
        let out = call_with("labels", &json!({"path": files.join("other.jpg"), "format": "json"}), &env).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["data"]["favorite"], true);
        // The store isn't touched: no writes means no .changed stamp moves.
        let stamp = std::fs::metadata(d.join("labels.db.changed")).and_then(|m| m.modified()).ok();
        // Search with label tokens, below the folder.
        let out = call_with("search_files", &json!({"query": "tag:holiday type:image", "folder": files}), &env).unwrap();
        assert!(out.starts_with("1 match") && out.contains("beach.jpg"), "{out}");
        let out = call_with("search_files", &json!({"query": "fav", "folder": files, "format": "json"}), &env).unwrap();
        let j: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(j["kind"], "search_results");
        assert_eq!(j["data"]["total"], 1);
        assert!(j["data"]["results"][0]["path"].as_str().unwrap().ends_with("other.jpg"));
        assert_eq!(std::fs::metadata(d.join("labels.db.changed")).and_then(|m| m.modified()).ok(), stamp);
        // No store at all: an empty answer, and nothing gets created.
        let none = Env { labels_db: d.join("missing/labels.db"), save_scans: false, ..Env::default() };
        assert!(call_with("labels", &json!({}), &none).unwrap().contains("No labels yet"));
        assert!(!d.join("missing").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    fn test_env(d: &Path) -> Env {
        Env { labels_db: d.join("no-labels.db"), save_scans: false, ..Env::default() }
    }

    #[test]
    fn bad_arguments_are_refused_not_defaulted() {
        // Hunt B B9.
        let d = temp("args");
        std::fs::write(d.join("a.txt"), b"hello").unwrap();
        let env = test_env(&d);
        let err = |name: &str, args: Value| call_with(name, &args, &env).unwrap_err();
        assert!(err("search_files", json!({"query": "a", "folder": d, "limit": -1})).contains("limit must be a whole number"));
        assert!(err("search_files", json!({"query": "a", "folder": d, "limit": "5"})).contains("limit"));
        assert!(err("search_files", json!({"query": "a", "folder": d, "limit": 2.5})).contains("limit"));
        assert!(err("search_files", json!({"query": "a", "folder": d, "sort": "bogus"})).contains("sort must be one of name, size, modified"));
        assert!(err("search_files", json!({"query": "a", "folder": d, "format": "bogus"})).contains("format must be one of"));
        assert!(err("search_files", json!({"query": 5, "folder": d})).contains("query must be a string"));
        assert!(err("search_files", json!({"kind": "movie"})).contains("Unknown kind"));
        // A folder that isn't there, or is a file, is an error, not "0 matches".
        assert!(err("search_files", json!({"query": "a", "folder": d.join("missing")})).contains("can't be opened"));
        assert!(err("search_files", json!({"query": "a", "folder": d.join("a.txt")})).contains("is a file"));
        // Relative paths would be read against this process's working folder.
        for rel in [".", "F:", "sub\\x", "a.txt"] {
            assert!(err("list_folder", json!({"path": rel})).contains("must be a full path"), "{rel}");
            assert!(err("file_info", json!({"path": rel})).contains("full path"), "{rel}");
        }
        assert!(err("compression_estimate", json!({"paths": ["."]})).contains("full path"));
        assert!(err("compression_estimate", json!({"paths": [1]})).contains("list of full paths"));
        assert!(err("compression_estimate", json!({"paths": []})).contains("required"));
        assert!(err("tree_map", json!({"path": d, "by": "weight"})).contains("by must be one of"));
        assert!(err("tree_map", json!({"path": d, "rescan": "yes"})).contains("rescan must be true or false"));
        assert!(err("labels", json!({"path": "x.jpg"})).contains("full path"));
        assert!(err("labels", json!({"favorites": 1})).contains("favorites"));
        assert!(err("list_folder", json!({})).contains("path is required"));
        // Good arguments still work; past the max is held at the max; 0 depth is 1.
        let out = call_with("search_files", &json!({"query": "a", "folder": d, "limit": 99999, "sort": "name", "format": "text"}), &env).unwrap();
        assert!(out.starts_with("1 match"), "{out}");
        assert!(call_with("list_folder", &json!({"path": d, "limit": 3.0}), &env).unwrap().contains("a.txt"));
        assert!(call_with("tree_map", &json!({"path": d, "depth": 0, "top": 0, "rescan": true, "format": "json"}), &env).is_ok());
        assert!(call_with("compression_estimate", &json!({"paths": d.join("a.txt")}), &env).is_ok());
        // Arguments that aren't an object.
        let r = handle_with(&json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "list_folder", "arguments": "C:\\"}}), &env).unwrap();
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("arguments must be an object"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn protocol_versions_and_batches() {
        // Hunt B B10.
        let init = |v: Value| handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": v}})).unwrap()["result"]["protocolVersion"].clone();
        assert_eq!(init(json!("2025-06-18")), "2025-06-18");
        assert_eq!(init(json!("2024-11-05")), "2024-11-05");
        assert_eq!(init(json!("1999-01-01")), PROTOCOL, "one we speak, not an echo");
        assert_eq!(init(json!(42)), PROTOCOL);
        // A batch gets an Invalid Request answer instead of silence.
        let r = handle(&json!([{"jsonrpc": "2.0", "id": 77, "method": "ping"}])).unwrap();
        assert_eq!(r["error"]["code"], -32600);
        assert!(r["id"].is_null());
        assert_eq!(handle(&json!("ping")).unwrap()["error"]["code"], -32600);
        // A reply from the client (we never ask) needs no answer.
        assert!(handle(&json!({"jsonrpc": "2.0", "id": 5, "result": {}})).is_none());
        assert!(handle(&json!({"jsonrpc": "2.0", "id": 6, "method": "ping"})).is_some());
    }

    #[test]
    fn scans_made_here_are_not_saved() {
        // Hunt B B8 / review C7: the MCP server only reads, trees' own scans included.
        assert!(!Env::default().save_scans);
    }

    #[test]
    fn kind_with_filter_tokens() {
        // Hunt B B5: kind + "size:>500" took the tokens as literal name text.
        let d = temp("kindtok");
        std::fs::write(d.join("big notes.txt"), vec![b'x'; 2000]).unwrap();
        std::fs::write(d.join("small notes.txt"), b"x").unwrap();
        std::fs::write(d.join("big.mp4"), vec![0u8; 2000]).unwrap();
        let env = test_env(&d);
        let out = call_with("search_files", &json!({"kind": "document", "query": "size:>500", "folder": d}), &env).unwrap();
        assert!(out.starts_with("1 match") && out.contains("big notes.txt"), "{out}");
        let out = call_with("search_files", &json!({"kind": "document", "query": "notes -ext:txt", "folder": d}), &env).unwrap();
        assert!(out.starts_with("0 matches"), "{out}");
        let out = call_with("search_files", &json!({"kind": "document", "folder": d}), &env).unwrap();
        assert!(out.starts_with("2 matches"), "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn long_tools_stop_when_cancelled() {
        let d = temp("cancel");
        std::fs::write(d.join("a.txt"), b"hello").unwrap();
        let env = test_env(&d);
        env.stop.store(true, Ordering::Relaxed);
        let e = call_with("search_files", &json!({"query": "a", "folder": d}), &env).unwrap_err();
        assert!(e.contains("cancelled"), "{e}");
        let e = call_with("compression_estimate", &json!({"paths": [d]}), &env);
        // A tiny estimate may finish before the first check; it must never hang.
        if let Err(e) = e {
            assert!(e.contains("cancelled"), "{e}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn file_info_on_a_big_folder_is_bounded() {
        // Hunt B B2 / B7: bounded count, and links aren't files.
        let d = temp("info");
        for i in 0..600 {
            std::fs::write(d.join(format!("f{i}.bin")), b"12345").unwrap();
        }
        let never = AtomicBool::new(false);
        assert_eq!(dir_size(&d, 1_000_000, Duration::from_secs(60), &never), (3000, 600, true));
        let (_, files, whole) = dir_size(&d, 256, Duration::from_secs(60), &never);
        assert!(!whole && files < 600, "{files}");
        let stop = AtomicBool::new(true);
        assert!(!dir_size(&d, 1_000_000, Duration::from_secs(60), &stop).2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn deep_folders_dont_overflow_a_small_stack() {
        // Hunt B B1: ~175 levels overflowed `trees --mcp` (1 MB main thread),
        // ~400 the app. Scan a 600-level chain on a 1 MB thread.
        let d = temp("deep");
        let mut p = d.clone();
        for _ in 0..600 {
            p.push("d");
        }
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("bottom.txt"), vec![b'x'; 10]).unwrap();
        let root = d.clone();
        let h = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(move || {
                let job = scan::test_job(root);
                let r = scan::run(&job).expect("scan");
                // The kept tree stops at TREE_DEPTH; everything is still counted.
                let mut depth = 0;
                let mut n = &r.tree;
                while let Some(c) = n.children.first() {
                    n = c;
                    depth += 1;
                }
                let copy = crate::agentcopy::tree_map(Path::new("x"), &r.tree, 6, 50, false);
                let bytes = bincode::serialize(&r.tree).unwrap();
                let back: scan::Node = bincode::deserialize(&bytes).unwrap();
                drop(back);
                (r.tree.files, depth, copy.text.len())
            })
            .unwrap();
        let (files, depth, _) = h.join().expect("deep scan overflowed");
        assert_eq!(files, 1);
        assert!(depth <= scan::TREE_DEPTH + 2, "{depth}");
        // And the same through the MCP tool.
        let out = call_with("tree_map", &json!({"path": d, "depth": 6, "format": "json", "rescan": true}), &test_env(&d)).unwrap();
        assert!(serde_json::from_str::<Value>(&out).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }
}
