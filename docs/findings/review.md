# trees 0.4.0 adversarial review

Read-only review of `origin/main` at b4b08e9 (trees 0.4.0). Nothing was fixed here.
Line numbers are against that commit.

"Perf PR" column: the open stacked perf branches. Branch to PR mapping assumed in
stack order: `perf/1-bench` #3, `perf/2-sort` #4, `perf/3-off-ui` #5,
`perf/4-search-merge` #6, `perf/5-extra-cols` #7, `perf/6-win-listing` #8,
`perf/7-ci-bench` #9. Check the numbers on GitHub before quoting them.

Severity: **critical** = remote compromise or silent loss of user data with no
user action; **high** = realistic attack/data loss/hang Gabe will hit;
**medium** = real bug, narrower trigger; **low** = hardening / edge case.

---

## 1. `src/share/` security

### S1. HIGH: "Send to trees" hands the home key to any device that announces itself over mDNS
- `src/share/mod.rs:495-532` (`send_to`), `src/share/discover.rs:72-89` (`handle`).
- Devices come from unauthenticated mDNS (`_trees._tcp`). `send_to` POSTs to
  `dev.addr` with header `X-Trees-Key: <home key>` in plain HTTP.
- Scenario: anyone on the Wi-Fi (a guest laptop, a compromised IoT box) announces
  `_trees._tcp` with TXT `name=Gabe's Laptop` (or `Mac mini`). Gabe picks it in
  right-click → Send to trees. The attacker receives the home key, plus a share
  link for the file. With the key it can: list every live share link with tokens
  (`GET /api/links`) and download them all, upload arbitrary files into Downloads
  (`PUT /api/upload?name=invoice.pdf.exe`), and push offers. Because every trees uses
  the same key ("put the same key on both"), the key unlocks all of Gabe's machines.
- A spoofer can also re-announce under the real device's mDNS full name; `handle`
  then replaces the real entry (`list.retain(|d| d.fullname != dev.fullname)`) so the
  genuine "Mac mini" item points at the attacker.
- Fix: never send the shared secret to an unauthenticated peer. Use a challenge
  (peer proves knowledge of the key with HMAC(key, nonce) first, sender then sends an
  HMAC-signed offer instead of the key itself), or pair devices once and pin a
  per-device key. At minimum, send `HMAC(key, body||timestamp)` instead of the key.
- Perf PR: no.

### S2. MEDIUM: "Home network only" is just "any RFC1918 / link-local peer": coffee-shop Wi-Fi, VPNs and Hyper-V/WSL switches all qualify
- `src/share/mod.rs:146-170` (`lan_ip`, `is_lan`, `peer_ok`), `discover.rs:108-110`
  (`enable_addr_auto` announces on every interface).
- Scenario: laptop with sharing on joins hotel / café Wi-Fi (10.x/172.16.x). Every
  guest on that network can reach the server, see the mDNS announcement with the
  device name, and hammer the key/token endpoints. A corporate VPN that hands out
  10.x makes `lan_ip()` pick the VPN adapter (route to 192.168.0.1 goes via the
  default route), so the server binds on the VPN address and the "home network" is
  the employer's network.
- Fix: check the Windows network category (`INetworkListManager`, only
  `NLM_NETWORK_CATEGORY_PRIVATE`) and pause sharing on Public networks; bind to the
  interface actually named in settings; restrict mDNS to that interface.
- Perf PR: no.

### S3. MEDIUM: unbounded thread-per-request + no concurrent-upload accounting = LAN DoS / disk fill
- `src/share/server.rs:31-35` (one OS thread per request, no cap),
  `server.rs:304-332` (`upload`): free-space check is per request, not reserved.
- Scenario A (DoS): a LAN client opens a few thousand slow connections
  (`/s/<anything>` or `/api/info` with a wrong key; each wrong-key request also
  sleeps 300 ms holding its thread). trees spawns a thread each (1 MB+ stack
  reserve), memory spikes, the process can abort on thread-spawn failure or the
  whole app stalls.
- Scenario B (disk fill): a phone (or anyone with the key, see S1) starts 20 parallel
  uploads of 10 GB each to a drive with 30 GB free. Each passes
  `upload_fits(len, free)` because nothing in flight is counted; together they fill
  the Downloads drive (Downloads is on C:, which already hit 0 GB once).
- Fix: a fixed worker pool (e.g. 16) with a bounded queue; track bytes reserved by
  in-flight uploads in `Hub` and subtract them in `upload_fits`; cap single upload
  size (setting); read timeouts on the request body.
- Perf PR: no.

### S4. MEDIUM: accepting an offer never checks free space; declared size is trusted
- `src/share/receive.rs:185-246` (`run`), `mod.rs:452-465` (`answer_offer`).
- The upload path keeps `UPLOAD_RESERVE` free; the receive path does not. An offer
  with `size: 900000000000` (or a real 200 GB file) is written until the disk is
  full; the part file then sits in Downloads at full-disk size, "Paused", until the
  user clicks Forget.
- Fix: in `answer_offer`/`run` require `upload_fits(total - have, free_space(dir))`
  before starting and re-check every few hundred MB; show the size in the Accept
  dialog in bold when it's over N GB.
- Perf PR: no.

### S5. MEDIUM: two transfers of the same link share one `.trees-part` file
- `src/share/receive.rs:70-73` (`part_path` = name + first 8 hex of token),
  `server.rs:216-227` (offers deduped only while still pending),
  `mod.rs:452-465`, `mod.rs:477-486` (`forget` deletes `t.part`).
- Scenario: sender clicks Send twice (or re-sends after "waiting for them to
  accept"), receiver accepts both. Two `share-receive` threads open the same part
  file, each `set_len(offset)` + writes at its own offset; result is interleaved or
  truncated data that still finishes as a "Received" file of the right length when
  both reach `total`. Or: Forget on the second entry deletes the first one's
  in-progress part file.
- Fix: refuse to start a Transfer whose `part` path is already owned by a live
  Transfer in `TRANSFERS` (dedupe by url on accept), and verify a content hash sent in
  the offer before `finish_part`.
- Perf PR: no.

### S6. LOW: the home key travels in URLs, cookies and page source
- `mod.rs:417-419` (`/phone?k=<key>` in the QR), `server.rs:183` (cookie value is the
  raw key, 30 days), `pages.rs:71-80` (key embedded in the phone page JS).
- Plain HTTP, so anyone sniffing the Wi-Fi gets it on first phone pairing; it also
  lands in the phone's browser history and any screenshot of the QR. The key never
  rotates by itself.
- Fix: QR carries a one-time pairing code that the server exchanges for a random
  per-phone session token (cookie), never the home key; expire sessions.
- Perf PR: no.

### S7. LOW: lockout is per IP and its table is unbounded inside the window
- `mod.rs:121-140` (`Guard::fail`): pruning at >1024 entries keeps every entry still
  inside its 10-minute window, so an attacker rotating IPv6 addresses (a whole /64 of
  `fe80::`/ULA, or spoofed v4 on the LAN) grows the map without bound and is never
  locked out. A LAN attacker spoofing the phone's IP can also lock the phone out.
  50-bit key keeps brute force impractical, so this is hardening.
- Fix: also rate-limit globally (token bucket for all failed auth), cap map size by
  evicting oldest, key IPv6 by /64.
- Perf PR: no.

### S8. LOW: no Host-header check (DNS rebinding) and no CORS/preflight handling
- `server.rs:130-251`. A malicious web page can, via DNS rebinding, make Gabe's own
  browser talk to the server from a LAN address. Today every useful endpoint needs a
  128-bit token or the header key, so impact is low, but OPTIONS preflights from any
  web page count as failed auth (`fail(hub, ip)`), so a page can lock out Gabe's own
  PC IP for 10 minutes.
- Fix: reject requests whose `Host` isn't the bound `ip:port`; answer OPTIONS with
  405 without counting a failure.
- Perf PR: no.

### S9. LOW: Range / length edge cases
- `server.rs:264-300`: `Content-Length` is taken from `metadata` before streaming; if
  the shared file is being written/truncated while served, tiny_http sends fewer bytes
  than promised and the receiver hangs until its 30 s read timeout, then retries from
  the part length (fine) but a browser shows a corrupt download. Multi-range requests
  are answered with the first range as 206 (allowed, but note).
- `receive.rs:209-214`: a 200 reply after a Range request restarts from 0 (good); a
  sender that ignores Range and sends 206 with a shifted start is rejected (good).
- No integrity check of received bytes (no hash in the offer), so on-path tampering
  on plain HTTP is undetectable. Fix: include SHA-256 (or the labels sampled hash +
  size) in the offer and verify before `finish_part`.
- Perf PR: no.

### S10. LOW: leftover temp files in Downloads
- `server.rs:314` (`.<token>.trees-upload`) is removed on error but not after a crash
  or a kill mid-upload; nothing sweeps them. Same for `*.trees-part` of transfers that
  were forgotten while trees wasn't running. Hidden-name files can be GBs.
- Fix: on start, list `Downloads\.*.trees-upload` older than a day and offer to clear
  (or move to Recycle Bin), never delete silently.
- Perf PR: no.

Good: tokens are 128-bit and shape-checked, links map only to stored absolute paths,
`safe_name` strips separators, ADS `:` and reserved names (but not `CONIN$`/`CONOUT$`,
nit), `reserve_unique` + `create_new` really never overwrites, constant-time compare,
HTML escaping on every page.

---

## 2. UI-thread stalls with huge result lists (bug #8: "Application Hang" with 113,832 results + native right-click)

Windows logs "Application Hang" when the UI thread doesn't pump messages for ~5 s.
The candidates below block the UI thread for seconds; H1 and H2 match the report best
(the hang started at the right-click on a result, right after selecting it).

### H1. HIGH (likely cause): SQLite writes on the UI thread with an 8-second busy timeout
- `src/app/tags.rs:91-110` (`for_entry`, called every frame for the selected file by
  the preview pane), `src/labels.rs:282-311` (`hash_for` does
  `UPDATE path_cache SET seen=...` / `INSERT ... ON CONFLICT` on every cache miss
  **and hit**), `src/labels.rs:206` (`busy_timeout(8000)`).
- The labels DB is shared with scrub. WAL lets readers through but writers queue.
  When scrub is writing (indexing, faces, a long transaction), selecting a file in
  trees makes the UI thread wait up to 8 s for the write lock: past Windows' 5 s
  threshold. Cache miss also reads ~200 KB of the file synchronously; on a sleeping
  external HDD (the Seagates) that's a 5-10 s spin-up on the UI thread.
- Extra: `tags.rs:58-75` + `:91-94`: when the changes file doesn't exist, `for_entry`
  sets `self.stamp = Some(UNIX_EPOCH)`, then `poll` sees `changed_stamp() (None) !=
  Some(EPOCH)` every 2 s, reloads, clears `sel.stamp`, so the selected file is
  re-hashed and `tag_counts()/people_counts()` re-queried on the UI thread every 2 s
  forever.
- `tags.rs:122-140` (`open_picker`) hashes every selected file synchronously: Tags…
  on 500 selected search results reads ~100 MB on the UI thread.
- Fix: move label lookups to a worker (request/response channel keyed by path +
  mtime, show chips when ready); make the `seen` UPDATE best-effort on a worker or
  batch it; UI-side connection with `busy_timeout(0)` and treat BUSY as "not yet";
  fix the stamp loop (compare `Option` as-is, don't invent EPOCH).
- Perf PR: no (none touch `tags.rs`/`labels.rs`).

### H2. HIGH (likely cause): the native shell menu runs entirely on the UI thread
- `src/app.rs:606-613` → `src/shell.rs:458-522`: `SHParseDisplayName` per selected
  path, `SHBindToParent`, `GetUIObjectOf`, `QueryContextMenu` (loads every shell
  extension: Defender, File Locksmith, WinRAR/7-Zip, cloud providers, MediaInfo-style
  handlers that open the video), then `TrackPopupMenuEx` and `InvokeCommand`.
- `QueryContextMenu` and the extensions' `Initialize` run before the menu's modal loop
  starts, so a slow extension or a slow/dying drive (E:) blocks message pumping for
  as long as it takes. With a multi-select (Ctrl+A on 113k results) it builds 113k
  PIDLs and a data object for all of them: guaranteed hang.
- Fix: cap the selection passed to the shell menu (e.g. >1,000 items → trees' own
  menu only), do `SHParseDisplayName` for all paths on a worker before showing the
  menu, and consider hosting the shell menu on a dedicated STA thread with its own
  hidden owner window so a stuck extension can't freeze the app window. The planned
  watchdog in bug #8 will confirm which one it was.
- Perf PR: no.

### H3. HIGH: a pinned folder / Place on an offline drive or NAS is stat'ed every frame
- `src/app.rs:1322` (`p.is_dir()` for each of 7 Places per frame), `app.rs:1344`
  (`p.is_dir()` for every pinned folder per frame), `app.rs:228`, `app.rs:1554`.
- `is_dir()` on an unreachable UNC path (`\\NAS\share`) or a disconnected mapped drive
  takes the SMB timeout (often 20-60 s) per call. One stale pin = the app freezes on
  every repaint, i.e. permanently "Not responding". A sleeping USB HDD costs a
  spin-up per frame until it wakes.
- Fix: cache existence per pinned path on a background thread (refresh every few
  seconds or on device-change notifications), never touch the filesystem in the
  sidebar's draw code.
- Perf PR: no.

### H4. HIGH: every search batch re-sorts and re-filters the whole result list on the UI thread
- `src/tab.rs:259-274`: each frame drains all pending batches, then
  `sort_entries(&mut self.entries)` (natural sort, allocating per comparison on main)
  over every result so far, a second stable `sort_by_key(group_rank)` and a full
  `refilter`. The search thread sends a batch every 120 ms while the walk runs, so
  with 100k+ results the UI spends most of its time sorting (O(n log n) per batch,
  quadratic overall), input lags by seconds.
- Fix: as in the perf branch: sort the batch on the worker and merge.
- Perf PR: **yes**, `perf/4-search-merge` (#6, merge instead of re-sort) on top of
  `perf/2-sort` (#4, allocation-free comparisons). `refilter` per batch remains O(n).

### H5. MEDIUM: library chips recompute `folder_facets` on every batch (and every frame when empty)
- `src/tab.rs:319-326` + `tab.rs:591-621`, called from `browser.rs:266` each frame in
  a library tab ("All videos").
- Cache key is `entries.len()`, so while results stream in, it recomputes on every
  frame that got a batch: 8 ancestor hash inserts per result (~900k for 113k
  results) and a sort of all distinct folders whose comparator calls
  `components().count()` twice per comparison. Several hundred ms per frame on 100k
  results. If the result has no chips (`lib_cache.1.is_empty()`), it recomputes on
  **every** frame even after the search is done.
- Fix: compute on the search worker (or incrementally per batch), cache the empty
  result too, precompute depth.
- Perf PR: no.

### H6. MEDIUM: selection lookups walk the whole visible list twice per frame
- `src/tab.rs:410-416` (`selected_entries` iterates all of `visible` and hashes each
  full `PathBuf` against `selected`), called per frame by `status_bar`
  (`app.rs:1606`) and `preview_pane` (`browser.rs:772`, which also clones the
  entries). 2 × 113k SipHash of ~80-byte paths per frame ≈ 10-30 ms per frame: every
  frame drops to ~30 fps or worse, compounding H4/H5. Ctrl+A on 113k also builds a
  113k-entry `HashSet<PathBuf>` (`tab.rs:469`).
- Fix: keep selection as a set of indices (or a bitset over `entries`) plus a cached
  count/bytes updated on change; `selected_entries` only when an action runs.
- Perf PR: no (`perf/3-off-ui` fingerprints listings but leaves `selected_entries`).

### H7. MEDIUM: MAX_RESULTS isn't a cap; "All videos" kept 113,832 results
- `src/search.rs:27`, `search.rs:335-345`: the cap is checked only after a batch is
  sent. Over a cached walk (4.6M items already in memory) the first batch is every
  match at once, so the tab gets 113k entries in one go (and `capped` flips with the
  status bar claiming "first 50000"). Libraries were meant to stay usable at 50k.
- Fix: truncate the batch to `MAX_RESULTS - found` before sending.
- Perf PR: no.

### H8. LOW: the drive walk is refreshed every minute and kept twice
- `search.rs:29` (`REFRESH_AFTER = 60 s`), `search.rs:154-180` (`pc_next`).
  Any search more than a minute after the last walk re-walks every drive with 16
  threads (4.6M entries, including the dying E: and sleeping externals), and the old
  and new walks (~400 MB each at 4.6M items) live side by side until the swap.
- Fix: use USN journal / `ReadDirectoryChangesW` for freshness, or raise to 10-30
  min, skip drives that are asleep, and drop the old walk as soon as the new one is
  usable.
- Perf PR: no.

(Commit 1 of the review; data-loss and correctness sections follow.)
