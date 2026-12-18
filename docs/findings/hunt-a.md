# Bug hunt A: GUI (trees 0.4.0, origin/main b4b08e9)

Hunter: Claude (hunt-a), 2026-12-17. Build: `F:\dev\trees-hunt-a-target\release\trees.exe`, config `TREES_CONFIG_DIR=F:\dev\scratch\hunt-a-cfg`.
Screenshots: `F:\dev\scratch\hunt-a\`. Test files: `F:\dev\scratch\hunt-a-files` (real drives only read).

**Method note.** Computer-use access couldn't be approved this session (Gabe was on Remote Control, so the
approval dialog wasn't reachable). So no clicks or keys were sent. Instead I:
- launched my own trees process with prepared `settings.json` states (view, theme, egg, tabs, columns),
  captured only that window (`PrintWindow`, script `F:\dev\scratch\hunt-a\cap.ps1`), and resized it with
  `SetWindowPos` (`rect.ps1`);
- timed the UI thread on big folders with `WM_NULL` round trips (`hang.ps1`);
- read the code behind each area in the brief for bugs that need input to hit.

So findings say **[seen]** (seen in the running app) or **[code]** (read in code, repro steps given, not
yet clicked through). Known bugs from `docs/BUGS-wed.md` are not repeated, except as "extra detail".

Severity: **High** = crash, data loss or a stall. **Med** = a feature is wrong or can't be reached.
**Low** = cosmetic or an edge case.

---

## High

### A1. Renaming to some names with accents crashes trees (panic in `invalid_name`) [code, then seen 2026-12-18]
- **Repro:** in `F:\dev\scratch\hunt-a-files`, F2 on `Leo.txt`, type `Leó.txt` (or `Joé`, `Zoë`, `Noé`, `abé.txt`),
  then Enter.
- **Expected:** the file is renamed.
- **Actual:** the stem upper-cased is 4 bytes with a multi-byte char in bytes 2-3, so `&stem[..3]` cuts
  inside a UTF-8 char and panics ("byte index 3 is not a char boundary"). There's no panic hook (BUGS-wed #8),
  so the window just disappears.
- **Where:** `src/entries.rs` `invalid_name`, line ~379: `stem.len() == 4 && numbered.contains(&&stem[..3])`.
  Use `stem.get(..3)` or compare on chars. The rename path is `fileops::rename` → `invalid_name`.

### A2. A settings.json that fails to parse silently resets every setting, then gets overwritten [code]
- **Repro:** put any type error in `settings.json` (for example a future or older build writes an `ExtraCol`
  or `Orient` variant this build doesn't know, or the file gets truncated), then start trees and close it.
- **Expected:** keep what can be read (or keep a backup) and say so.
- **Actual:** `Settings::load` does `serde_json::from_str(..).ok().unwrap_or_default()`, so one bad field means
  defaults for everything: pinned folders, groups, face decks, tabs, **share_key** (the home network key).
  The next save overwrites the old file, so it's gone. Downgrading 0.4.x → 0.3.x after adding a deck or an
  extra column is enough to hit this.
- **Where:** `src/settings.rs` `Settings::load`. Suggest: on a parse error, copy to `settings.json.bad-<time>`
  and toast; give the enums `#[serde(other)]` fallbacks.

### A3. Opening trees with a folder argument throws away the saved tabs on exit [seen + code]
- **Repro:** save tabs (open 3 tabs, close trees). Then start `trees.exe "F:\dev\scratch\hunt-a-files"` (what
  "Open in trees" or a folder shortcut does), and close it.
- **Expected:** the old tabs come back next time (plus the new folder), or at least they're still saved.
- **Actual:** with an argument, `App::new` opens only that folder (app.rs ~220-231), and `on_exit` saves
  `settings.tabs` from the open tabs only (app.rs ~1969). So the saved tabs are overwritten by the one folder.
  An empty argument (`trees.exe ""`) does the same and opens Home (seen: screenshot `12-tabs.png` run 1).
- **Where:** `src/app.rs` `App::new` (start/tabs branch) and `on_exit`.

### A17. The 50,000-result cap doesn't hold once the drives' list is cached (extra detail for BUGS-wed #8) [code]
- **Repro:** search anything on This PC once (this warms the cached walk of every drive), then click
  Libraries → All videos (or search `type:video` on This PC).
- **Expected:** at most `MAX_RESULTS` (50,000) results, then "capped".
- **Actual:** `start_with` takes **every** finished chunk in one go (`walk.chunks[seen..]`), filters them all and
  sends one batch, and only *then* checks `found >= MAX_RESULTS`. With a finished walk the first batch is all
  the matches, so Gabe got 113,832 results in one batch, and the UI thread had to take and sort all of them at
  once. That fits the hang in #8.
- **Where:** `src/search.rs` `start_with`: take chunks in slices, and truncate the batch to
  `MAX_RESULTS - found`.

## Med

### A18. Search misses files made in the last minute [code]
- **Repro:** search `hunt` in `F:\dev\scratch` (this caches a walk). Within 60 s, make
  `F:\dev\scratch\hunt-a-files\fresh-hunt.txt` (Ctrl+Shift+N style, or in another app), then search `fresh-hunt`.
- **Expected:** it's found.
- **Actual:** `folder_walk` reuses the cached walk (the PC walk, or the last folder walk) while it's under
  `REFRESH_AFTER` (60 s), so the new file isn't in it. Deleted files keep showing too. "I just saved it and
  search can't see it" is a bad first impression.
- **Where:** `src/search.rs` `folder_walk` / `Walk::stale`. Invalidate (or rescan) the dirs trees itself
  changed (fileops, rename, new folder), and the current folder when its listing reloads.

### A19. Old walks can't be cancelled, so searching several big folders runs several full walks at once [code]
- **Repro:** search in `C:\Users`, then straight away in `F:\dev`, then in `E:\`.
- **Expected:** the walks you've moved away from stop.
- **Actual:** `Walk::start` spawns a 16-thread rayon walk with no cancel flag; `folder_walk` just replaces
  `c.folder`, and the old walk keeps reading the disk until it's done. The search's `cancel` only stops the
  matcher thread. On spinning drives (the dying E:) that's a lot of seeking.
- **Where:** `src/search.rs` `Walk` / `visit` (needs an `AtomicBool` checked in `visit`).

### A20. Pinned folders and groups call `is_dir()` on the UI thread every frame [code]
- **Repro:** pin a folder on the NAS or a USB disk, then let the NAS sleep or pull the disk (an offline SMB
  server that still resolves takes seconds to answer).
- **Expected:** the sidebar greys the pin out without blocking.
- **Actual:** `sidebar` runs `p.is_dir()` for each pinned path (app.rs ~1344), for group members (~1482,
  ~1554) and for Places (~1322) on every frame. One check on an offline share took 2.8 s here
  (`\\hunt-a-nohost\share`). Windows caches the negative answer for an unknown host, so my test didn't stall
  (`13-deadpin.png`), but a sleeping or half-down NAS doesn't get that cache. Probable cause for "Not
  responding".
- **Where:** `src/app.rs` `sidebar`: check existence in the background (with the drives poll) and cache it.

### A4. `-type:` / `-ext:` / any negated filter token is treated as a positive filter [code]
- **Repro:** in a folder, search `-ext:ts` or `-type:video` or `-in:node_modules`.
- **Expected:** leave those out (the hint list says `-` means "leave out").
- **Actual:** `tokens()` sets `neg` for keyed tokens, but `Query::parse` ignores `t.neg` when `t.key` is set, so
  `-ext:ts` shows only .ts files and `-in:node_modules` searches only inside node_modules. That's the opposite of
  what was asked, and it's the natural way to write "All videos but not node_modules" (see BUGS-wed #7).
- **Where:** `src/query.rs` `Query::parse` (key branch never reads `t.neg`); needs exclude lists for kinds,
  exts, `in:`.

### A5. `modified:>=X` and `modified:<=X` act like `>` and `<` for dates [code]
- **Repro:** search `modified:>=2026-12` or `modified:<=2026`.
- **Expected:** `>=2026-12` includes December; `<=2026` includes 2026.
- **Actual:** `">" | ">="` both set `after = span.1` (the end of the span), and `"<" | "<="` both set
  `before = span.0`, so the named month or year is left out.
- **Where:** `src/query.rs` `Query::parse`, the `"modified" | "changed" | "date"` arm.

### A6. Type-ahead can never start with "m" [code, then seen 2026-12-18]
- **Repro:** in a folder with `Music`, `mood`, `movie.mp4` (all in `hunt-a-files`), with no hover video,
  type `m` or quickly `mo`.
- **Expected:** jumps to `Music` / `mood` (Explorer does).
- **Actual:** `keyboard()` skips type-ahead when the text is exactly `m` or `M`, because M is the hover-mute
  key, even when nothing is playing. Typing `mo` fast makes the buffer start with `o`, so it jumps to the
  wrong file.
- **Where:** `src/app.rs` `keyboard()`, the type-ahead guard `!(text.len() == 1 && "mM".contains(&text))`.
  Only use M for mute while a hover preview is playing.

### A7. The tab strip runs off the window, so the + button and later tabs can't be reached [seen]
- **Repro:** open 12 tabs (Ctrl+T ×11) in a 1336 px window.
- **Expected:** tabs shrink, scroll, or show an overflow list; `+` stays visible.
- **Actual:** every tab is a fixed 190 px (`tab_strip`, `let w = 190.0`). About 6.5 fit, and the rest plus the
  `+` button are clipped off the right edge with no scroll. Screenshot `F:\dev\scratch\hunt-a\12-tabs.png`.
- **Where:** `src/app.rs` `tab_strip`.

### A8. At small window sizes the toolbar and details columns are clipped [seen]
- **Repro:** size the window to its minimum (720×420 inner; I used 736×459 outer).
- **Expected:** everything fits or collapses (Gabe's "UI always fits the window" rule).
- **Actual:**
  - toolbar: the pane toggle is cut in half, and Space, theme and Feedback are gone (`06-small.png`);
  - details view: only the Name column is visible; Date/Type/Size are clipped with no horizontal scroll,
    because `w_name` has `.max(160.0)` and the fixed columns don't shrink (`06-small-details.png`);
  - the sidebar (210) and insights pane (340) don't give way, so the file list gets about 150 px of 736.
- **Where:** `src/app.rs` toolbar layout; `src/browser.rs` `details_view` (`w_name` / fixed widths); side panels.

### A9. Extra details columns quietly disappear when the Name column would fall under 200 px [seen]
- **Repro:** turn on Items, Subfolders, Newest inside and Type mix (header right-click) with the insights pane open
  at 1336 px.
- **Expected:** the columns show (Name gets narrower), or the menu says they're hidden for lack of room.
- **Actual:** only `Items` shows; the other three are dropped and still look ticked in the menu
  (`02-details.png`). With the pane closed (`11-winsxs.png`) they all show.
- **Where:** `src/browser.rs` `details_view`, the `>= 200.0` loop over `extra_cols()`. Extra detail for BUGS-wed #5.

### A10. A thumbnail or icon that fails once stays failed for the whole session, so icons differ from run to run [seen + code]
- **Repro:** start trees on `F:\dev\scratch\hunt-a-files` a few times.
- **Expected:** same-type files get the same icon every time.
- **Actual:** `a.txt` gets trees' drawn TXT icon in some runs and the shell's (Sublime) icon in others;
  `big.bin` and `big2.bin` swap between a blank page and the BIN badge from run to run (`01-start.png`,
  `03-light.png`, `07-wide.png`, `12-tabs.png`). `Thumbs::poll` stores `None` for a failed
  `shell::thumbnail` and `get` never retries a key that's in `textures`, so a transient failure (COM busy,
  file just written) is permanent until restart.
- **Where:** `src/thumbs.rs` `poll`/`get` (cache `None` with a retry time, or don't cache failures from
  `shell::thumbnail`). Also `forget()` doesn't clear `pending`/`order`.

## Low

### A11. "1 folders" in folder faces [seen]
- `F:\dev\models` face reads "25.3 MB / 1 file · 1 folders" (`09-fdev.png`). Singular is handled for files
  but not folders. **Where:** `src/faces.rs:289` and `src/app/folders.rs:424` (also `agentcopy.rs:115`, `folderinfo.rs:149`); a `plural()` already exists in `space/tips.rs`.

### A12. Insights "items here" doesn't match the status bar [seen]
- In `C:\Users\<me>`, the status bar says **92 items** but insights says **94 items here** (`12-tabs.png` run 1):
  insights counts hidden files (NTUSER.DAT, desktop.ini) that the list hides. Say "(2 hidden)" or count the
  same way. **Where:** insights summary in `src/folderinfo.rs` / `src/app/folders.rs`.

### A13. Tied ring-legend rows swap order between runs [seen]
- With two types at the same size (Images 16 B, Audio 16 B), the legend shows Images/Audio in one run and
  Audio/Images in the next (`05-noir.png` vs `05-nes.png`). The sort has no tie-break. **Where:** insights
  "What's in it" sort (`src/folderinfo.rs`).

### A14. Window title is always "trees" [seen]
- The taskbar and Alt+Tab can't tell two trees windows apart; Explorer shows the folder name. **Where:**
  `main.rs` sets the title once; update it with `ViewportCommand::Title` on navigation.

### A15. About 1 s with no response at startup [seen]
- `hang.ps1`: the first `WM_NULL` round trip takes 825-1330 ms on every launch (small folder or WinSxS), and
  then stays under 250 ms. Windows doesn't flag that as a hang, but it's the first-frame cost (fonts, GL,
  drives?). Big folders afterwards (C:\Users, F:\dev, a node_modules, WinSxS with 21,540 items and all extra
  columns) had **no** stalls over 250 ms in 15-25 s.

### A16. Wildcard `?` matches one byte, not one character [code]
- `entries::wildcard`/`glob` work on bytes, so `caf?` doesn't match `café` (é is 2 bytes), but `caf??` does.
  **Where:** `src/entries.rs` `glob`; iterate over chars.

### A21. Ctrl+Minus / Ctrl+Plus scale the whole UI (egui's default keyboard zoom) [code]
- egui's `zoom_with_keyboard` is on by default and nothing turns it off. So Ctrl+- (a browser habit) shrinks
  all text under the 14 px floor, nothing in the menus shows it, and only Ctrl+0 resets it.
  **Where:** `App::new`: `ctx.options_mut(|o| o.zoom_with_keyboard = false)`, or make it a real, persisted
  View → Zoom.

### A22. Tree map card names are cut by character count, not width [code]
- `chars = ((card_w - pad - 20) / 7.6)` (app/treemap.rs ~382) assumes about 7.6 px per char, so wide (CJK,
  emoji) or all-caps names overflow the card, and narrow names get cut early. Use the galley width (egui
  elides with `LayoutJob` wrap/`max_rows`).

---

## Not reached (needs input; for the next hunt with computer-use)
Right-click menus, the decks editor, Shift+wheel on faces, hover peek, unified search and scope button,
libraries, tree map Across/Down/Auto and line styles, "+N more" cards, zoom/pan, and the What's using space
screen were only read in code (A17-A22), not clicked. The tree map and space screens can't be opened from
settings alone.

---

## Interactive pass (2026-12-18, computer-use)

Same build and config. This time with real clicks and keys on the hunt window (top monitor). Screenshots
`F:\dev\scratch\hunt-a\i*.jpg`. Tool limits, so not findings: modifier+click (Ctrl/Shift+click,
Ctrl+wheel) from the tool didn't reach egui as modifiers (keys like Ctrl+A did), and an instant
press+release on the tree map canvas isn't a click there (a 150 ms press is). Real mice are fine.

### High

#### B1. Clicking two different items within 0.3 s opens the second one [seen + code]
- **Repro:** in `hunt-a-files`, click `Leo.txt`, then within 0.3 s click `a.txt` (or Ctrl+click several
  files quickly to multi-select, or click a popup's close button and then a file).
- **Expected:** `a.txt` gets selected.
- **Actual:** `a.txt` opens in its default app (Sublime opened here; later `clip.ts` started scrub the same
  way). egui's `double_clicked()` only checks time (`max_double_click_delay` 0.3 s), not that both clicks hit
  the same spot (egui 0.31 `input_state` ~l.970), and `item_response` acts on `resp.double_clicked()`. On an
  .exe or a script that **runs it**. Quick Ctrl+click multi-select is the common way to hit it.
- **Where:** `src/browser.rs` `item_response` (and the tree map, `app/treemap.rs` ~605): keep the last clicked
  index + time and only open when the double click lands on the same item (or check
  `pointer.press_origin` distance).

### Med

#### B2. The native context menu runs mid-frame and nothing repaints afterwards [seen + code]
- **Repro:** select `clip.ts`, right-click folder `sub1`, pick **Tree map** (or **Analyze**). Don't move the mouse.
- **Expected:** `sub1` is highlighted while the menu is up; the tree map opens when you pick it.
- **Actual:** the menu shows over the *old* frame (`clip.ts` still highlighted, `i05-rclick-sel-stale.jpg`).
  After picking, the window stays as it was: `sub1` highlighted but the side panel and status bar still
  show `clip.ts` ("1 selected · 14 bytes", `i06-sidepanel-stale.jpg`), and the tree map/space screen only
  appear 2-4 s later or on the next mouse move. With **Analyze** the whole window went blank grey for
  over a second first (`i02-space-blank-window.jpg`). A hover peek stayed up with the pointer elsewhere.
  Clicks sent right after closing the menu with Esc were lost, then seemed to arrive together, which is
  how B1 got hit the second time.
- **Where:** `src/app.rs` `apply` → `Action::ContextMenu` / `BackgroundMenu` call `shell::context_menu`
  (TrackPopupMenu, modal) inside `update`. Defer it to the start of the next frame (after a repaint with
  the new selection), and `ctx.request_repaint()` after it returns.

#### B3. Shell menu entries show twice for files and folders [seen]
- **Repro:** right-click `a.txt` or `sub1`.
- **Actual:** "Unlock with File Locksmith" and "Rename with PowerRename" are each listed twice
  (`i04-folder-menu-dupes.jpg`). `Leo.txt` showed them once. The menu also still has **Open in sift**
  next to **Open in trees**: the 0.3 verb is left over after the rename.
- **Where:** `src/shell.rs` `context_menu` (looks like both the item's and a second handler's
  `QueryContextMenu` add their verbs; dedupe by verb/command string); installer/first run should remove
  the old `sift` verb keys.

#### B4. Tree map: Curved lines in Down layout cross other cards [seen]
- **Repro:** tree map of `hunt-a-files\sub1`, **Down**, Lines: **Curved**.
- **Actual:** curves to the second and third rows go from the root across `253 smaller files` and
  across neighbouring cards in the row (`i01-treemap-down-curved.jpg`). Rounded and Straight use the
  rails and look right.
- **Where:** `src/app/treemap.rs`, the curved edge drawing: in a wrapped (Down) grid route through the
  column rail like Rounded does.

#### B7. Dropping files on a folder in the file list does nothing [seen + code]
- **Repro:** in `hunt-a-files`, drag `Leo.txt` onto the `mood` folder (face or name) and let go.
- **Expected:** `Leo.txt` moves into `mood`.
- **Actual:** `mood` lights up as a drop target with the `Leo.txt` chip (`i10-drop-on-folder.jpg`), but on
  release nothing happens and the file stays put (checked on disk). `grid_view` calls `background()` before
  the tiles, and egui's `contains_pointer` is true for **every** widget under the pointer (egui 0.31
  `hit_test.rs`: "All widgets that contains the pointer"), so the background's `dnd_release_payload` takes
  the payload first, with the current folder as target. `DropOn` then filters out paths whose parent is the
  target, so it's a silent no-op. Same order in details view. Drag-to-folder is one of the most used
  Explorer moves.
- **Where:** `src/browser.rs` `background` (take the payload only when no item is under the pointer, e.g.
  check `item_rects` at the pointer, or run it after the tiles and skip if one took it).

#### B8. Searching while "What's using space" is open leaves the space screen up [seen]
- **Repro:** right-click a folder → Analyze, then type `file1` in the search box.
- **Expected:** the results show (or search stays inside the space screen).
- **Actual:** the tab title and breadcrumb change to "Search results for file1" and the status bar says 111
  items, but the space screen keeps covering them until **Back to files** (`i07-search-under-space.jpg`).
- **Where:** `src/app.rs` search start: set the tab's view back to `TabView::Files`.

#### B9. Ctrl+F (and F3/Ctrl+E) doesn't select the text already in the search box [seen]
- **Repro:** search `size:>1mb`, click the file area, press Ctrl+F, type `theme:win98`.
- **Expected:** the new text replaces the old (Explorer and browsers select all on Ctrl+F).
- **Actual:** it's appended: `size:>1mbtheme:win98`, which runs a broken search. Ctrl+A pressed right after
  Ctrl+F (same frame) goes to the file list's select-all instead, because `typing` is read before the box
  gets focus.
- **Where:** `src/app.rs` `focus_search` handling: select all (`TextEditState` cursor range) when focusing.

#### B10. Tabs can't be dragged to reorder, and have no right-click menu [seen + code]
- **Repro:** open 3 tabs, drag the first to the end.
- **Actual:** nothing moves; tabs are `Sense::click()` only, and there's no tab menu (close others,
  duplicate) and no full-title tooltip for names cut at 22 chars.
- **Where:** `src/app.rs` `tab_strip`.

#### B11. Scope "Everywhere" keeps the folder breadcrumb, and sticks for later searches [seen]
- **Repro:** in `hunt-a-files`, search `size:>1mb`, click the scope button (Everywhere).
- **Actual:** it now searches every drive (25,802 results and climbing), but the path still reads
  `This PC › F: › dev › scratch › hunt-a-files › Search results…` (`i08-scope-everywhere-crumb.jpg`), and the
  box's placeholder stays "Search everywhere" in other folders and tabs afterwards, so the next quick search
  in a small folder walks all drives. Two tooltips (the box's and the button's) also overlap there.
- **Where:** `src/app.rs` search/breadcrumb (show `This PC › Search…` for an all-drives search); keep scope
  per search, or reset it on navigation.

#### B12. Insights shows "Looking inside…" forever for search results [seen]
- **Repro:** search `file1` in `hunt-a-files` with the insights pane open.
- **Actual:** the pane shows the folder icon, `hunt-a-files` and a spinner "Looking inside…" for the whole
  session (over 2 minutes, through several searches), never a summary or "pick an item".
- **Where:** insights pane for `Location::Search` in `src/app/folders.rs` / `src/folderinfo.rs`.

### Low

#### B5. "N smaller files" isn't smaller [seen]
- `sub1` has 300 files of 3 bytes. Tree map and "What's using space" show `253 smaller files` next to
  cards of the same size (`i03-space-sub1.jpg`), and which names get cards is arbitrary on ties
  (file1, file10, file100… shown, file2…file9 hidden). Say "253 more files" when sizes tie, and
  tie-break by natural name order. **Where:** `src/space/scan.rs` / `tmap` aggregate naming and sort.

#### B6. "Size 14 bytes (14 bytes)" in the side panel [seen]
- Under 1 KB the exact-bytes suffix repeats the same number. **Where:** side panel details in
  `src/browser.rs` (only add the "(N bytes)" part when the human size is rounded).

#### B13. Library chips: same-named folders look the same, and chips reorder while results stream in [seen]
- All videos shows two `nvidia` chips and two `Fortnite` chips with nothing to tell them apart, and as counts
  grow a new chip (Movies) jumps in at position 2 and pushes the rest right, under the pointer
  (`i09-library-chips.jpg`). Add the parent folder on a tie; freeze the order while the pointer is over the row.
  **Where:** chip row in `src/browser.rs` (search results header).

#### B14. Esc doesn't close the Keyboard shortcuts window (Ctrl+/) [seen]
- Only its × works (`i13-help-esc.jpg`). Same likely for Folder faces. **Where:** `src/app.rs` help window.

#### B15. Search hints: `modified:` label runs into its description [seen]
- In the hint list the `modified:` key overlaps "when it changed…" (`i11-win98-hints.jpg`, all themes).
  **Where:** search hint popup layout (fixed key column width is too narrow for `modified:`).

#### B16. Noir egg keeps colored chart and drive bars [seen]
- `theme:noir` makes folders case files, but the ring legend (blue/orange/green/red) and the red C: bar stay
  in color (`i12-noir.jpg`). **Where:** egg palette for kind colors in `src/theme.rs`.

#### B17. Small text in the Folder faces editor and tree map [seen]
- The ◀ ▶ × buttons, the help line in Folder faces, and "click to list"/sizes on tree map cards are below the
  14 px floor at 100% scale. **Where:** `src/faces.rs` `deck_editor` (`small_button`), `src/app/treemap.rs` `f(12.5)`.

### Confirmed by clicking (earlier [code] findings)
- **A1 seen:** F2 on `hunt-a-files\Leo.txt`, typed `Leó`, Enter: the window vanished at once (process gone,
  file not renamed). Still the top crash.
- **A3 seen again:** after the relaunch the three tabs from the crashed session were gone (and the crash
  meant they were never saved either; see A1 + BUGS-wed #8, no panic hook).
- **A6 seen:** with nothing playing, typing `m` or `mo` selects nothing; `n` jumps to `notes.md`.
- **A10 seen again:** in the relaunch `a.txt` had the TXT badge (Sublime icon before), `big.bin` a blank page.

### Housekeeping for the coordinator
- `open_application("Trees")` (to focus the hunt window) **launched the installed trees**
  (`%LOCALAPPDATA%\Programs\trees\trees.exe`, PID 23332) on Gabe's real config. Auto mode blocked me from
  stopping it, so it is still running; close it from its window when convenient.
- B1 launched Sublime Text (`hunt-a-files\a.txt`, PID 41632) and a windowless scrub for `clip.ts`
  (PID 36568, the 14-byte fake .ts). Both are still running for the same reason.
- My hunt PIDs 46128 (crashed in the A1 test) and 46256 (closed from its window) are gone.

### Not reached in this pass
Shift+wheel on folder faces and Ctrl+wheel zoom (the tool's modifiers don't reach egui), native menus on
search results (the result rows use the same `item_response` path, so B2 applies), drag *out* of the app.
