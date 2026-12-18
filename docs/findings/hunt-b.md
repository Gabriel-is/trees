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
| B3 | Medium | MCP / agentcopy | `tree_map` JSON has no node budget: 47.8 MB for a 160k-file folder at depth 6 x top 50; the text stops silently at 120 lines |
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

| S1 | **High** | sharing server | One request with a huge `Content-Length` crashes trees, **no key needed** (any device on the LAN) |
| S2 | **High** | phone upload | A phone upload that is cut off or refused (507) crashes trees, or allocates its whole remaining size in RAM |
| S3 | Medium | phone upload | Free space is checked per upload, not for uploads in flight: two 210 GB uploads on a 210 GB drive both start |
| S4 | Medium | sharing server | Big downloads have no `Content-Length` (chunked), so browsers and phones show no size or progress; HEAD has none either |
| S5 | Low | safe_name | Names over 180 characters lose their extension (`xxx….mp4` saved as `xxx…`) |
| S6 | Low | safe_name / offers | Bidi controls (U+202E) pass through: `photo\u202Egpj.exe` shows as `photoexe.jpg` in the prompt, toast and Explorer |
| S7 | Low | lockout | 8 dead or mistyped links in 10 min lock the whole address out of everything, valid links and the right key included |
| S8 | Low | sharing server | No connection limit: 300 idle half-open connections = 367 threads; no header size limit (200 KB header accepted) |
| S9 | Low | offers | Offers past 20 are dropped but answered `{"ok":true}`; the Accept check has no free-space reserve (uploads keep 512 MB) |
| S10 | Low | share links | `/s/<t>/file` serves on any method (POST, DELETE); multi-range requests get only the first range |
| S11 | Low | phone upload | `.trees-upload` part files are left behind when trees dies mid-upload, and are never cleaned up |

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
answer: **47.8 MB** of JSON for a 20-wide, 4-deep folder (160k files), while the text half is 120 lines. When the 120-line cap is hit the text just stops; no "… N more" or "(cut short)" line, so a reader (human or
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
`hunt_b_flow_cost_with_200k_children`: 27-82 ms per frame (two runs) (10k children: well under 1 ms).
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


---

# Local sharing (`src/share/`)

Setup (PowerShell): two instances with their own config and Downloads, the same home key, sharing on. A share link
needs no click: seed `share_links.json` in the config dir before launch (`LinkStore::load` reads it; tokens are 32
lowercase hex, paths absolute).
```powershell
foreach ($i in 1,2) { $cfg="F:\dev\scratch\hunt-b-cfg$i"; mkdir -Force $cfg, "F:\dev\scratch\hunt-b-dl$i" | Out-Null
  @{share_on=$true; share_key='HUNTBKEY23'; share_name="HuntB-$i"} | ConvertTo-Json | Set-Content -Encoding utf8 "$cfg\settings.json" }
# (cfg1\share_links.json: see "seeded links" below)
$env:TREES_CONFIG_DIR='F:\dev\scratch\hunt-b-cfg2'; $env:TREES_DOWNLOADS_DIR='F:\dev\scratch\hunt-b-dl2'
$p = Start-Process $T -ArgumentList 'F:\dev\scratch\hunt-b-files' -PassThru -RedirectStandardError F:\dev\scratch\tmp\trees2-err.txt
& F:\dev\scratch\main\move-to-top.ps1 -ProcessId $p.Id
```
`TREES_OPEN_VIEW=shared-links` / `phone` open those windows at start (both fine; the phone window shows the QR once the
server is up). Binding checked with `Get-NetTCPConnection -State Listen -OwningProcess <pid>`: only
`192.168.0.210:47640` / `:47641` (the LAN address; the second instance took the next port), plus a `127.0.0.1`
ephemeral listener per process (looks like mdns-sd's internal wake-up socket; not part of the share server).
Peers outside private/link-local ranges get 403 (unit-tested; Tailscale 100.64/10 is correctly not "home").

## S1 (High): any LAN device can crash trees with one request, no key

tiny_http 0.12 throws away an unread request body in `EqualReader::drop` with `let mut buf = vec![0; remaining]`. The
server answers 401/404/429/507 without reading the body, the `Request` is dropped, and the allocation of
`Content-Length` bytes fails: "memory allocation of … bytes failed", then abort (`0xC0000409`). It happens before any key
check matters (401 path), on the share-link path (404), and even when the address is locked out (429).

Repro (Python, from any machine on the LAN; sharing on):
```python
import socket; s = socket.create_connection(("192.168.0.210", 47641))
s.sendall(b"GET /api/info HTTP/1.1\r\nHost: x\r\nContent-Length: 1000000000000000\r\n\r\n"); print(s.recv(100))
```
Expected: 401 and trees keeps running. Actual: `HTTP/1.1 401 Unauthorized`, then trees is gone (exit `C0000409`;
stderr: `memory allocation of 1000000000000000 bytes failed`, backtrace in `tiny_http::util::equal_reader::EqualReader`
`Drop`). Same with `GET /s/<any token>` + a big `Content-Length`. A smaller value (a few GB) is allocated and zeroed for
real: a memory-exhaustion lever, one request per GB.
Repro test: `hunt_b_huge_content_length_aborts_the_process` (ignored: it kills the test process).
Suspected: `src/share/server.rs` `handle` (every early `req.respond`) + tiny_http. Fix ideas: refuse requests whose
`body_length()` is over a small limit (e.g. 64 KB) on every route except `PUT /api/upload`, and for those respond with
`Connection: close` and make sure the reader is not drained (e.g. take the reader out with `req.into_reader()` /
`as_reader()` and drain at most N bytes yourself, or wrap the socket); or patch/upgrade tiny_http (its drop should
read into a fixed 4-64 KB buffer, which is a one-line upstream fix worth sending).

## S2 (High): a cut-off or refused phone upload crashes trees

Same root cause, on the normal path. `upload` copies `take(len)` of the body; if the phone stops early (user cancels,
screen locks, Wi-Fi drops) `io::copy` returns short, the part file is removed, the 400 goes out, and the drop then tries to
allocate the *remaining* bytes. A phone sending a file bigger than the free space gets 507 and the same crash.

Repro: `python -I tools/hunt-b/upload_race.py 192.168.0.210 47641 HUNTBKEY23 F:\dev\scratch\hunt-b-dl2` (two uploads
that each claim 210 GB, then the client closes): trees dies, stderr
`memory allocation of 210116852736 bytes failed`, and two 0-byte `.xxxxxxxxxxxx.trees-upload` files stay in Downloads
(S11). With a modest file (say a 2 GB video cancelled at 10%) the drop allocates and zeroes ~1.8 GB, then reads until EOF.
Suspected: `src/share/server.rs` `upload`. Same fix as S1.

## S3 (Medium): concurrent uploads can fill the drive

`upload` checks `upload_fits(len, free)` against the free space *now*; uploads already streaming are not counted. Two
(or ten) uploads that each fit all start, and together fill the Downloads drive past the 512 MB reserve (the write then
fails and that part is deleted, but other apps hit a full disk meanwhile).
Repro: `tools/hunt-b/upload_race.py` prints `A no answer within 3 s: accepted…` and `B … accepted` for 2 x 210 GB on a
drive with 210.7 GB free. Expected: B gets 507. Fix: keep a running total of bytes reserved by in-flight uploads (and
accepted receives) in `Hub`. Suspected: `src/share/server.rs` `upload`, `src/share/mod.rs` `upload_fits`.

## S4 (Medium): downloads are sent chunked, without Content-Length

`serve_file` passes `Some(n)` as the data length, but tiny_http switches to `Transfer-Encoding: chunked` above its
`chunked_threshold` (32 KB by default). So every real download has no `Content-Length`: browsers show "unknown size"
and no progress or time left, some download managers and players refuse, and `HEAD` reports no size either. Small ranges
(under 32 KB) do get a length.
Repro: `curl.exe -s -D - -o NUL http://192.168.0.210:47640/s/<token>/file` shows `Transfer-Encoding: chunked`, no
`Content-Length`; `curl.exe -sI …/file` likewise. Expected: `Content-Length: 300000`. Fix:
`Response::new(...).with_chunked_threshold(usize::MAX)`. Suspected: `src/share/server.rs` `serve_file`.

## S5 (Low): long names lose their extension

`safe_name` keeps the first 180 characters, so `400 x's + ".txt"` is saved as `xxx…x` with no extension (then
`xxx… (2)`), and Windows no longer knows what it is. Repro: upload with a 404-character name (share_probe `upload`
phase), or `hunt_b_safe_name_keeps_the_extension`. Fix: shorten the stem, keep the extension. `src/share/mod.rs`
`safe_name`.

## S6 (Low): bidi control characters pass through names and sender names

`safe_name` and `offer_from` drop `is_control()` characters, but U+202E (RIGHT-TO-LEFT OVERRIDE) and friends are format
characters (Cf), so `%E2%80%AEtxt.exe` is saved as `\u202Etxt.exe`, which Explorer, the toast ("Received … from a
phone") and the Accept prompt draw as `exe.txt`. The classic extension spoof. Needs the home key, so it's a key holder
(a phone you paired, another trees) or malware on one. Repro: share_probe `upload` phase, `hunt_b_safe_name_drops_bidi_controls`.
Also seen: `COM¹.txt` / `LPT²` are accepted (fine on this Windows 11, but they are reserved device names on older
Windows 10 builds). Suspected: `src/share/mod.rs` `safe_name`, `src/share/receive.rs` `offer_from` (`from`).

## S7 (Low): the lockout punishes honest mistakes and locks out everything

Every 404 on `/s/…` counts as a strike (expired link, revoked link, file deleted, a mistyped URL, the bare `/`), and 8
strikes in 10 minutes lock that address out of *all* routes for 10 minutes: valid share links and the right key get 429.
A phone that retries a dead link a few times can't upload or download anything; the receiving trees of a Send-to whose
link was revoked is locked out of the sender. Repro: open an expired link 8 times
(`curl.exe http://192.168.0.210:47640/s/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2` with that link expired), then
`curl.exe http://192.168.0.210:47640/s/<valid token>/file` → 429. Concurrency doesn't break it (100 parallel wrong keys:
7 evaluated, 93 refused). Ideas: don't count well-formed tokens that *used to* exist (keep revoked/expired tokens for a
while), or lock only the key routes and keep links on a separate, more lenient counter. `src/share/server.rs` `handle`, `fail`.

## S8 (Low): no limits on connections, threads or headers

tiny_http keeps a thread per connection and the server adds one per request. 300 idle half-open connections (headers
never finished) were all held: the process had 367 threads, and nothing times them out. A 200 KB header and 5000 headers
were accepted. On a home LAN this is a nuisance-level DoS (thousands of connections = thousands of 2 MB-stack threads).
Repro: share_probe `headers` phase. Ideas: a semaphore on request threads, a read timeout on the socket, a cap on header bytes.

## S9 (Low): offers

- `POST /api/offer` past 20 queued offers answers `{"ok":true}` but drops the offer (25 sent, 25 "ok", 20 kept). The
  sender's toast says "waiting for them to accept" forever.
- Any key holder can keep the Accept/Decline modal up by re-posting offers (each needs a click; no rate limit per sender).
- The Accept check is `free > size` (no reserve, unlike uploads' 512 MB), the size comes from the sender, and the
  receive loop never rechecks free space, so accepting a file that just fits fills the drive to 0 bytes.
- `size: 10^15` and `url` on port 1 are accepted (prompt shows 909 TB and disables Accept: fine).
Suspected: `src/share/server.rs` `/api/offer`, `src/app/sharing.rs` `offer_prompt`, `src/share/receive.rs` `run`.

## S10 (Low): routing nits on share links

- `/s/<token>/file` answers any method the same as GET (POST and DELETE stream the file). Should be GET/HEAD only.
- `Range: bytes=0-1,4-6` gets a single-part 206 for the first range only. Allowed-ish, but a 200 (ignore the header) is the
  safer answer for multi-range.
- A `Range` starting at 0 counts as a new download (`start == 0`), so a video player that re-requests `bytes=0-` while
  seeking inflates the count.

## S11 (Low): upload part files can be left behind

`.xxxxxxxxxxxx.trees-upload` files are only removed by the upload that made them. After a crash (S2) they stay in Downloads
forever (0 bytes here, but a crash after 3 GB leaves 3 GB). Nothing sweeps them at start. `src/share/server.rs` `upload`.

### Checked and fine (sharing)

- Path traversal: `/s/../share_links.json`, `/s/..%2f..%2fsettings.json/file`, `%2e%2e`, backslashes, `C:\Windows\win.ini`,
  `C:/…`, `/../../Windows/win.ini`, `%00`, `//etc/passwd`, `/api/../api/info`, `/API/INFO`, uppercase tokens: all 404 (or
  401/429), nothing outside the stored link path is ever served. Tokens must be 32 lowercase hex.
- Upload names: `../../evil.txt`, `..\..\`, `C:\Windows\evil3.txt`, `CON`, `con.txt`, `NUL.tar.gz`, `%00`, `..`, empty,
  trailing dots/spaces: all land in Downloads under a cleaned, new name; existing files are never overwritten (`(2)` names).
- Chunked uploads → 411; short bodies → 400 and the part file is removed (when trees survives, see S2); huge lengths → 507.
- Ranges: `0-9`, `-5`, `1-1`, `n-1-` style, past-end (416 with `bytes */len`), reversed (416), `-0` (416), oversize suffix
  (whole file), `0-u64::MAX` (clamped), non-`bytes` units (416), spaces trimmed. Zero-byte file: 200 with length 0.
- Keys: wrong key 401 (+300 ms), lowercase key refused, cookie works for GET only (PUT with cookie → 401), `?k=` only on
  `/phone`, CORS preflight gets 401 (so a web page can't upload with the header). Cookie is HttpOnly + SameSite=Strict.
- Expired and folder links → 404; a hostile stored name (`<img src=x onerror=…>`) is escaped on the page and
  percent-encoded in `Content-Disposition`.
- Offers must point back at the sender's own address and a share-link path.
- Sharing off: the server is stopped (unit test `everything_else_needs_the_key_and_off_means_off`).

### Seeded links used above (`F:\dev\scratch\hunt-b-cfg1\share_links.json`)

`…a1` noise.bin (300,000 bytes, live), `…a2` a.log (expired), `…a3` a folder, `…a4` a zero-byte file, `…a5` live, stored
name `<img src=x onerror=alert(1)>.txt`. Tokens are `aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1`…`5`.

---

## Test status

`build-turn.ps1 test --release hunt_b '--' --test-threads=1 --skip deep_chain` on 0.4.0: 5 pass, 8 fail (the bugs above:
B3 x2, B4, B6, B12, B13, S5, S6), 1 ignored (S1, aborts the process when run:
`trees-<hash>.exe hunt_b_huge_content_length --ignored --nocapture` → `memory allocation of 1000000000000000 bytes failed`,
exit `C0000409`). `hunt_b_flow_deep_chain_on_a_small_stack` and `hunt_b_deep_steps_on_a_small_stack` are driven by
`tools/hunt-b/steps.py` (one process per depth, since an overflow aborts).

Cleanup done: my GUI instances stopped by PID; the 400- and 2500-level chains under `hunt-b-files` deleted (they
crash any trees that scans F:); other test files, config dirs `hunt-b-cfg*`, `hunt-b-mcpcfg`, `hunt-b-dl*` left in
`F:\dev\scratch` for reruns.
