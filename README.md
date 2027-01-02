# trees

A file explorer for Windows with live video previews and a disk-space map.

trees does the everyday Explorer jobs (browse, tabs, copy/move/rename/delete
with undo, the real right-click menu with every shell extension, Properties,
Open with, search, drag and drop with Explorer) and adds:

- **Video previews like Scrub**: rest the mouse on a video and it plays,
  hopping through the file; Shift+wheel skims, a speaker button turns sound
  on, a thin bar seeks. The preview pane plays the selected video with full
  controls. Shift+right-click shows an info card with length, resolution,
  codecs, HDR, audio and subtitle tracks.
- **What's using space**: scan a drive or folder and get a sunburst map you
  can drill into, space by type (movies, TV, games, code, photos, build
  junk...), space added per month and what changed since the last scan, a
  used-space history for every drive, cleanup suggestions (build folders,
  caches, duplicates, old installers, re-encode candidates, the Recycle Bin)
  and the largest files, with recycling straight from those screens.
- **Fast search**: This PC searches every drive as you type. Folders are
  walked on 16 threads and every name is kept in memory, so the second
  search is instant.
- **Libraries**: every video, song, picture or document on the PC in one
  list, narrowed by the folders that hold most of them.
- **Shelves**: several folders, files from anywhere, and a tag if you like, in
  one view. Right-click → Put on shelf; nothing moves on disk. Shelves follow
  what you rename or move in trees.
- **Pictures**: open one to look at it, crop, turn, flip, straighten or resize
  it, change its light and color, and save it as JPG, PNG, WebP or BMP. Draw on
  it with a pen, arrows, boxes, ovals and text, put other pictures on it, or
  black something out. Each is a layer you can move, hide or remove until you
  save; the saved file is one flat picture. Nothing changes on disk until you
  save, and the picture from before goes to the Recycle Bin.
- **Pins and groups**: drag pinned folders to reorder; save the open tabs as
  a group ("Work", "Videos") and reopen them all with one click.
- **Claude**: right-click → Ask Claude about this opens a Claude session
  already told what the file is (Claude Code in that folder if installed,
  else claude.ai). `trees --mcp` is a read-only MCP server that works with
  any MCP client, Claude first: search with filter tokens, folder summaries,
  tree maps, disk usage and cleanup ideas, compression estimates, and your
  tags and favourites. `claude mcp add trees -- "C:\path\to\trees.exe" --mcp`
  (Tools → Connect trees to Claude copies that line; Tools → Copy MCP config
  for other clients copies the `mcpServers` JSON).
- **Agents** (off until you turn it on): Tools → Agent access lets an agent use
  trees while you watch. Deleting always asks you first.
  See [docs/agents.md](docs/agents.md).
- **Movable panels**: drag a side panel by its top edge, use View → Panels, or
  edit `layout.toml` while trees runs.
- **Copy for agents**: every analysis (insights cards, tree map, space
  summary, cleanup ideas, search results, compression estimates) has Copy
  (readable text) and Copy for agents (JSON: `kind`, `path`, `generated`,
  `trees_version`, `data`), the same formats the MCP tools answer in.
- **Sharing on the home network** (Tools → Share on home network, off
  until you turn it on): right-click a file → Copy share link gives a link
  anyone on the Wi-Fi can open in a browser to download it ("too big for a
  text message, here's a trees link"); links last 24 hours, survive restarts
  and can be revoked in Tools → Shared links. Send to trees offers a file to
  another computer running trees (found over mDNS); it accepts and pulls the
  file into Downloads, resuming if interrupted, and can pass it on. Tools →
  Phone shows a QR code for a page where a phone uploads into Downloads and
  downloads what's shared: each code signs one phone in, once, and Shared
  links lists the signed-in phones with Forget. Computers pair the first time
  one sends to the other: both show a code to compare (both need trees 0.4.1
  or newer). Links are 128-bit random and map to one stored
  file; wrong tries lock an address out; received files carry Windows' "from
  another device" mark. Sharing only runs on networks you turned it on in and
  pauses on any other. What one computer offers another is encrypted; the
  files themselves go over plain HTTP on the home network for now.
- **Install and updates**: `trees-X.Y.Z-windows-x64-setup.exe` installs per
  user (no admin), adds Start menu, "Open in trees" on folders, and an
  optional desktop icon. Installed copies check GitHub releases, download
  the next setup in the background, verify its SHA-256, and install it when
  trees closes (Tools → Install updates automatically).
- **Menus**: File, Edit, View, Go, Tools, Help along the top, every item
  with its shortcut; Help → Keyboard shortcuts (Ctrl+/) lists them all.
- **Test & feedback** (F1): a built-in checklist and notes, exported as a
  Markdown report. See [docs/TESTING.md](docs/TESTING.md).

Themes: Dark, Light, Dark Grey, Paper and scrub's skins (Soap, Sunset,
Aurora, Vaporwave, Ember, Ocean, Kyiv...), from the moon/sun button in the
toolbar. Space scans are saved, so the space screens reopen instantly and
refresh behind the scenes.

## Build

```
cargo run                                  # Linux/Windows, debug
scripts\fetch-libmpv.ps1                   # Windows: libmpv for video previews (vendor\mpv)
scripts/package-windows.sh                 # Linux: cross-build + zip for Windows (dist/)
cargo test
```

In a test that guards a limit, write the number itself, not the constant: a
test that compares with the constant passes whatever its value is.

Undo the change a test is for, and see that test fail, before it counts. A test
that passes anyway may never have got to what it is for.

Rust + [egui](https://github.com/emilk/egui) (OpenGL). Video comes from
[libmpv](https://mpv.io), loaded at runtime: without it trees still runs, just
without video previews. On Linux install `libmpv2` (Debian/Ubuntu); the Windows
zip ships mpv's official LGPL build next to `trees.exe`.

Linux runs today for development (no native shell menu or Explorer
thumbnails there yet); Windows is the target.

## Layout

| File | What it does |
|---|---|
| `src/app/menubar.rs` | The menu bar, keyboard shortcuts and credits windows |
| `src/update.rs` | Update checks, download + SHA-256 check, install on exit |
| `installer/trees.iss` | Inno Setup script (CI builds the setup .exe) |
| `src/app.rs` | window, toolbar, sidebar, tabs, keyboard, actions |
| `src/browser.rs` | thumbnail grid, details list, preview pane, info card |
| `src/tab.rs` | per-tab state: listing, selection, history, search, watcher |
| `src/shelf.rs`, `src/app/shelves.rs` | shelves: several folders and tagged files as one listing |
| `src/picture.rs`, `src/tone.rs`, `src/layers.rs`, `src/app/pictures.rs`, `src/app/pictures/` | pictures: the changes and how they're saved; light and color; what's drawn on them; the editor's screen |
| `src/fileops.rs` | copy/move/recycle/delete jobs, conflicts, undo |
| `src/shell.rs` | Windows shell: context menus, clipboard, thumbnails, Properties |
| `src/preview.rs`, `mpv.rs`, `surface.rs`, `gl_procs.rs` | libmpv players rendering into GL textures |
| `src/thumbs.rs` | thumbnail workers and cache |
| `src/space/` | disk scan, categories, history, cleanup tips, their screens |
| `src/search.rs` | parallel walk + in-memory name index behind search and libraries |
| `src/mcp.rs` | `trees --mcp`: read-only MCP server (search, folders, analyses, labels) |
| `src/app/agent.rs` | Agent access: the commands, what asks first, the panel layout |
| `src/agentcopy.rs` | Copy / Copy for agents formats for every analysis |
| `src/eggs.rs` | Easter egg themes (type `theme:` secrets in search) |
| `src/claude.rs` | Ask Claude about this |
| `src/theme.rs` | themes and skins |
| `src/feedback.rs` | the Test & feedback window |

## Credits

The video preview engine comes from [scrub](https://github.com/Gabriel-is/scrub);
the storage categories, junk rules and cleanup ideas come from the Glass
widget's storage dashboard. Same author for both.

AGPL-3.0-only. See [LICENSE](LICENSE).
