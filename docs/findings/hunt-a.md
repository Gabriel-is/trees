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

### A1. Renaming to some names with accents crashes trees (panic in `invalid_name`) [code]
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

## Med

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

### A6. Type-ahead can never start with "m" [code]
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
