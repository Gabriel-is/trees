# Bug hunt B: MCP, local sharing, copies / compression / tree map (trees 0.4.0)

Hunted on 2026-12-17 against `origin/main` b4b08e9 (0.4.0), branch `claude/trees-hunt-b`.
No GUI driving by mouse. The app was only launched for crash checks (moved to the top monitor).
Bugs already in `docs/BUGS-wed.md` (on `claude/drag-out`) are not repeated.

Tools used, all in the repo so they can be rerun:
- `tools/hunt-b/mkfiles.py`: builds the test trees under `F:\dev\scratch\hunt-b-files` (empty, 10k files, zero-byte files,
  odd names, compressible files, a junction, and the deep chains). The deep chains were deleted again after testing,
  because they crash any trees that scans `F:\` (see B1). Recreate them only when you need them, and delete them after.
- `tools/hunt-b/mcp_drive.py` + `cases1.json` / `cases2.json`: drive `trees.exe --mcp` over stdio.
- `tools/hunt-b/deep_bisect.py`, `tools/hunt-b/steps.py`: find the depth that overflows.
- `tools/hunt-b/share_probe.py`: raw-socket HTTP probes of the share server.
- `src/hunt_b_tests.rs`: repro tests (`build-turn.ps1 test --release hunt_b '--' --nocapture --test-threads=1`).
  They assert the *expected* behaviour, so the ones listed below fail on 0.4.0.

Severity: **High** = crash, data loss, or security hole. **Medium** = wrong answer or a stall that users will hit.
**Low** = edge case, cosmetic, or spec nit.

Run every command below in **PowerShell on Windows** unless it says otherwise. `$T` = `F:\dev\trees-hunt-b-target\release\trees.exe`.

---

## Summary

| # | Sev | Area | One line |
|---|-----|------|----------|
| B1 | High | space scan (app + MCP) | A folder nested ~400 deep crashes the app (stack overflow); ~175 deep crashes `trees --mcp` tree_map/disk_usage |
| B2 | Medium | MCP | Every tool runs synchronously on one thread with no time or size bound; `file_info` on a big folder walks all of it (51 s on `F:\dev\scratch`), and timed-out searches and estimates keep running |
| B3 | Medium | MCP / agentcopy | `tree_map` JSON has no node budget (depth 6 x top 50); the text half stops silently at 120 lines |
| B4 | Medium | compress | Nested or repeated paths are counted twice (1.9 MB becomes 4.6 MB) |
| B5 | Medium | MCP search | `kind` + `query` ignores filter tokens (`size:>500` with `kind: document` finds 0) |
| B6 | Low | compress | A junction passed as the root estimates nothing ("Nothing to compress here.") |
| B7 | Low | MCP file_info | Folder file counts include junctions and symlinks as files |
| B8 | Low | MCP | "Only reads" is not quite true: `tree_map` / `disk_usage` write scan caches into the config folder (`disk_usage` ignores `Env::save_scans`) |
| B9 | Low | MCP | Bad or missing args are silently replaced by defaults; nonexistent `folder` gives "0 matches" instead of an error |
| B10 | Low | MCP protocol | `initialize` echoes any protocol version; a JSON array (batch) gets no reply at all |
| B11 | Low | MCP list_folder | No cap on `limit` (10k items = 360 KB reply; a 1M-item folder would be ~40 MB) |
| B12 | Low | tree map layout | `flow()` runs every frame and clones the name path per child; 200k children = 27 ms per frame |
| B13 | Low | agentcopy text | Names containing newlines or `- ` / `##` break the markdown text copy (POSIX builds only) |

(Sharing findings: see the second half.)

---

## B1 (High): deep folders crash the app and the MCP server (stack overflow)

`space::scan::scan_dir` recurses once per folder level (through rayon `into_par_iter().map(scan_dir)`), so stack use
grows with depth. Measured with `tools/hunt-b/steps.py` (one process per run):

| Where it runs | Stack | Overflows at |
|---|---|---|
| `trees --mcp` (tools run on the main thread) | 1 MB | between 150 and 200 levels |
| the app's `trees-scan` thread (`scan::start`) | 2 MB | between 350 and 400 levels |

The layout recursion (`treemap::across` / `hang`) also overflows a 1 MB stack, at 2500 levels, everything open
(not reachable by default; noted for the fix).

Repro (app), with a 400-level chain (`mkfiles.py` makes `deep`):
```powershell
$env:TREES_CONFIG_DIR='F:\dev\scratch\hunt-b-cfg-gui'; $env:TREES_OPEN_VIEW='treemap'
$p = Start-Process $T -ArgumentList 'F:\dev\scratch\hunt-b-files\deep' -PassThru; Start-Sleep 8; $p.Refresh(); '{0:X}' -f $p.ExitCode
```
Expected: a tree map. Actual: the process dies within a second, exit `C00000FD` (STATUS_STACK_OVERFLOW). The Application
log has event 1000 "Faulting application name: trees.exe … Exception code: 0xc00000fd". No crash log (no panic hook
can catch an overflow). The same happens for the space view on a drive that contains such a folder anywhere.

Repro (MCP): `python -I tools/hunt-b/deep_bisect.py tree_map 150 200` and `... disk_usage 100 200`:
```
tree_map 150 levels below: exit 0x0 reply=True
tree_map 200 levels below: exit 0xc00000fd reply=False  thread 'main' has overflowed its stack
disk_usage 200 levels below: exit 0xc00000fd reply=False
```
Claude Code just sees the server vanish.

Deep trees are uncommon but real: old npm `node_modules` nesting, runaway "New folder\New folder\…" scripts, backup
tools that nest snapshots, the 2500-level chain I made for testing (which would have crashed anyone scanning `F:\`).

Suspected: `src/space/scan.rs` `scan_dir` (recursive); also `mcp.rs` running scans on the 1 MB main thread.
Fix ideas: make the walk iterative (explicit stack of pending dirs, build nodes bottom-up), or at least run the MCP
tools and the scan on a thread with a big stack (e.g. 64 MB) and stop descending past a depth limit, marking the node
partial. Check `Node`'s recursive `Drop`, bincode (de)serialize and `agentcopy::tree_json` at the same time; they
were fine at 2000 / 1000 / 200 levels on 1 MB.

## B2 (Medium): MCP tools have no time or size budget and can't be cancelled

`mcp::serve` reads one line, runs the tool to completion on the main thread, then reads the next. Nothing handles
`notifications/cancelled`, and:
- `file_info` on a folder calls `dir_size`, an unbounded walk: `F:\dev\scratch` (52k files) took **51 s**; a whole
  drive takes many minutes. Every later request (even `ping`) waits behind it.
- `search_files` waits up to 120 s, `compression_estimate` up to 300 s, then answers with what it has, but the
  search thread / estimate job keeps running (the cancel flag is a fresh `AtomicBool` nobody sets; `compress::Job`
  is never cancelled). Repeated calls stack up background walks.
- `disk_usage` / `tree_map` on a drive can take 10-60 s+ (documented, but no progress and no cancel).

Repro: `python -I tools/hunt-b/mcp_drive.py $T tools/hunt-b/cases1.json F:\dev\scratch\hunt-b-mcpcfg`,
case "info drive root F": `51.21s … size: 29.7 GB in 51782 files`.

Expected: bounded answers (file_info on a folder: use a saved scan, or cap the walk like `folderinfo::summarize`
does at 400k and say "at least"), cancellation honoured, and background work stopped on timeout.
Suspected: `src/mcp.rs` `serve`, `call_with` ("file_info" → `dir_size`, "search_files", "compression_estimate").

## B3 (Medium): tree_map JSON is unbounded; text truncation is silent

`agentcopy::tree_map` caps the text at `TREE_TEXT_LINES` (120) but `tree_json` emits every node down to `depth` with
`top` children each. With the MCP maxima (depth 6, top 50) a bushy folder yields megabytes of JSON in one tool
answer. When the 120-line cap is hit the text just stops; no "… N more" or "(cut short)" line, so a reader (human or
agent) thinks it saw the whole tree.

Repro: `hunt_b_tree_map_json_is_unbounded` (20-wide, 4-deep tree, 160k files) and
`hunt_b_tree_map_text_truncation_is_silent` in `src/hunt_b_tests.rs`.
Expected: a node budget for the JSON (like `JSON_ITEMS` elsewhere, e.g. 2000 nodes, then `"truncated": true`), and a
closing line in the text when it was cut. Suspected: `src/agentcopy.rs` `tree_map`, `tree_text`, `tree_json`.

## B4 (Medium): compression estimate double-counts nested and repeated paths

`compress::run` walks every given path independently. A folder plus a subfolder of it (or the same folder twice) is
counted twice. The app usually passes one selection level, but the MCP tool takes any list, and agents do pass
overlapping lists.

Repro: `hunt_b_compress_double_counts_nested_paths`:
`one: 3 files 1900000 bytes; nested+dup: 7 files 4600000 bytes`.
Same via MCP: `compression_estimate {"paths": [comp, comp\sub, comp]}`.
Expected: the same totals as for `comp` alone. Fix: canonicalize, dedup, drop paths inside another given path.
Suspected: `src/compress.rs` `run` (the `for p in &job.paths` loop).

## B5 (Medium): MCP search_files with `kind` ignores the query's filter tokens

With `kind` set, the query is applied with `entries::matches_filter(&e.name, &query)`, a plain name filter, so tokens
like `size:>500`, `modified:<7d`, `ext:`, `in:` are taken as literal text and match nothing.

Repro (cases2, "search kind+tokens"): `{"kind": "document", "query": "size:>500", "folder": "...\\odd"}` → `0 matches`,
though 16 documents there are over 500 bytes. `{"kind":"document","query":"amp"}` works.
Expected: the query parsed with `Query::parse` and combined with the kind (or `type:` token). Suspected: `src/mcp.rs`
`call_with` "search_files" (`found.retain(|e| entries::matches_filter(...))`).

## B6 (Low): a junction (or symlink) given as the estimate root is skipped

`compress::run` uses `symlink_metadata` for the roots; a junction is neither `is_dir` nor `is_file` there, so it is
marked partial and nothing is counted. Repro: `hunt_b_compress_junction_root` (`junction root: 0 files, partial=true,
headline=Nothing to compress here.`); MCP: `compression_estimate {"paths": ["...\\junction-to-comp"]}`.
Expected: follow a link the user picked explicitly (only links found *inside* the walk should be skipped).
Suspected: `src/compress.rs` `run`, the roots loop.

## B7 (Low): file_info counts junctions/symlinks inside a folder as files

`mcp::dir_size` treats anything not `is_dir()` as a file; a junction's `file_type()` is a symlink, so it is counted as a
0-byte file. Repro: `file_info` on `F:\dev\scratch\hunt-b-files` said 10027 files; `folder_summary` on the same folder
says 10,026 (the right number). Suspected: `src/mcp.rs` `dir_size` (skip `ft.is_symlink()`).

## B8 (Low): the MCP server writes to the config folder

The module doc and the `initialize` instructions say "Every tool only reads". `tree_map` (via `Env::save_scans`, true
outside tests) and `disk_usage` (always; it ignores `env.save_scans`) save `scans\*.bin` into the config folder,
replacing the app's own saved scan for that root. A drive's scan file can be large. After cases2 the test config dir
had 4 new `.bin` files. Not user data, but it is a write, it can replace a fresher app scan with a partial one, and the
test seam (`save_scans: false`) doesn't cover `disk_usage`. Suspected: `src/mcp.rs` "disk_usage" arm.

## B9 (Low): MCP args are silently defaulted

- `limit: -1`, `limit: "5"`: ignored, default used (no error). `sort: "bogus"`, `format: "bogus"`: silently default.
- `folder` that doesn't exist, or is a file: `0 matches (0 bytes) in 0.0 s, 0 items looked at.` instead of an error.
- `path: "."` or `"F:"` resolve against the MCP process's working directory (cwd of whatever started it), which an
  agent can't know. Relative paths should be refused like share links refuse them.
- `arguments` given as a string: "path is required" (OK, but the message could say arguments must be an object).
Suspected: `src/mcp.rs` `call_with`.

## B10 (Low): protocol nits

- `initialize` with `protocolVersion: "1999-01-01"` answers `"protocolVersion": "1999-01-01"`. The spec says the server
  answers with a version it supports when it doesn't support the requested one (`2025-06-18` here).
- A JSON array line (a batch, which MCP 2025-06-18 no longer allows) gets **no reply at all**: `handle` finds no `id`
  and treats it as a notification. A client waiting for id 77 hangs. Should answer `-32600 Invalid Request`.
- `{"id": null, "method": "ping"}` is answered (fine either way).
Suspected: `src/mcp.rs` `handle`.

## B11 (Low): list_folder has no upper bound

`limit` is not clamped (search clamps to 2000). `limit: 99999999` on the 10k folder gave a 360 KB reply; a folder with
a million entries would produce tens of MB. Suspected: `src/mcp.rs` "list_folder".

## B12 (Low, perf): the tree map layout is rebuilt every frame and costs O(children)

`app/treemap.rs` calls `tmap::flow` every frame. `Ctx::split` loops over *all* children and clones the name path for
each one past `show` just to ask `promoted`, and `more_card` collects and sums all the rest. Real scans lump small
files ("N smaller files"), so this bites only folders with very many subfolders, but then it is per frame:
`hunt_b_flow_cost_with_200k_children`: 27 ms per frame (10k children: well under 1 ms).
Fix: skip the clone when `promoted` is empty (the app's closure already checks `is_empty`, but only after the clone),
and cache the flow until the tree, the window or the choices change. Suspected: `src/treemap.rs` `Ctx::split`,
`more_card`; `src/app/treemap.rs` around line 365.

## B13 (Low): odd names in the text copies

`tree_text`, `space_data`, `search_results` print names raw. A name with a newline (possible on Linux/macOS) splits an
item over lines, and a name starting `- ` or `## ` reads as a new bullet or heading. JSON stays valid (checked:
quotes, tabs, backslashes, emoji, empty names round-trip). Repro: `hunt_b_odd_names_in_copies`.
Suspected: `src/agentcopy.rs` (escape control characters in the text form).

### Checked and fine (MCP and copies)

- 8.3 short paths (`C:\PROGRA~1`), `\\?\` verbatim paths, `\\localhost\F$` UNC, forward slashes, `..` segments, unicode
  and emoji names, `%`/`&`/`'`/`#`/`$`/`` ` `` in names: listed and searched correctly. A bogus UNC host fails in 2.7 s
  with a clear error. `NUL` / `C:\CON` give errors, no hang.
- Empty folder, zero-byte files: no NaN, valid JSON; by-count shares add up (5 x 20%).
- Unknown tools, missing names, unknown methods: proper errors. Parse errors: `-32700` with `id: null`.
- Labels with no store: "No labels yet", and nothing is created.
- `tree_map` depth/top are clamped (0 becomes 1).
- Search results are capped at 50k (reports 56,811 because the cap is checked per batch; fine).
