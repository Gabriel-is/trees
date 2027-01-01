# Peers: what trees can learn from other open-source explorers and task managers

Status: **Lab research, 2026-12-17.** No product code. Every item below that
changes what a user sees needs an approved design before Build (the "needs
approval" column). Items marked "no" are internal (speed, memory, robustness)
and can go straight to a design note plus a perf bite, like bites 1-8 in
[perf-design.md](../perf-design.md) (on the `perf/*` branches, PRs #3-#9).

Effort is rough: **S** is a day or less (a few hundred lines), **M** is a few
days, **L** is a week or more.

## First: trees has no license yet

`main` has no `LICENSE` file and the README says "No license chosen yet". Until
one is chosen the code is "all rights reserved", and that blocks two things in
this note:

- **Borrowing MIT / Apache code** (rustyfiles, glint, fx, czkawka's core, dua,
  bottom...) is fine under any license, but the copied files must keep their
  copyright and license notice. Put them in a `THIRD_PARTY_NOTICES.md`.
- **Borrowing AGPL / GPL code** (Arke, Argus, krokiet) is only possible if trees
  is AGPL-3.0 or GPL-3.0 itself.

Recommendation: add AGPL-3.0 (the plan for every personal project) before the
first borrowed line lands. **Needs Gabe's OK.** Every dependency trees uses today
is compatible with it. libmpv is loaded at runtime as LGPL. `notify` is CC0.
`nucleo`, if adopted, is MPL-2.0, which is fine too.

## Top 10: steal this

Ranked by impact ÷ effort.

| # | Steal | From (license) | Impact | Effort | Fits trees? / needs approval | One-line recommendation |
|---|---|---|---|---|---|---|
| 1 | **"What's using this file?"** through the Restart Manager | rustyfiles `lockers.rs` (MIT), hypertask `filelock.rs` (MIT), `restart-manager` crate (MIT/Apache) | High: turns "file in use" from a dead end into an answer | **S** | Yes / **needs approval** (new menu item, an "End process" button) | Build it first. Offer it on every "in use" failure in `fileops.rs` and on right-click. Admin is never needed. |
| 2 | **Hover prefetch**: list a folder while the pointer rests on it | glint `nav/prefetch.rs` (MIT) | Medium: folders feel instant (glint: 47 ms to open 100k files, 11 ms after hovering) | **S** | Yes / no (invisible) | Fill a small listing cache from the folder under the pointer after ~150 ms, dropped when the folder's modified time changes. |
| 3 | **Duplicates that are really duplicates**: size, then a 64 KB BLAKE3 hash, then the full hash | rustyfiles `duplicates.rs` (MIT), czkawka core (MIT), Spacedrive sampled hash (Apache) | High: trees offers to recycle "duplicates" it found by **name + size**, which is wrong both ways | **S-M** | Yes / **light approval** (the cleanup screen's numbers change) | Run the hash tiers on the scan's size groups, count hard links once, never open cloud placeholders, and cache hashes by (path, size, mtime). |
| 4 | **Recycle without the shell's file-by-file engine**, and replace the `trash` crate | rustyfiles `fastrecycle.rs` (MIT), dua's `dua-trash` (MIT) | High: 20,000 files take 47 s in Explorer and 0.2 s in Arke and rustyfiles. `trash` 5.4.2 is the **final release** (repo archived, unmaintained) | **M** | Yes / no for the crate swap; **approval** for the fast path (it writes `$R`/`$I` entries itself) | Swap `trash` for a small `IFileOperation` module now. Add the one-rename fast path behind a setting later. |
| 5 | **Saved search index, caught up from the USN journal without admin** | rustyfiles `usn.rs` + `nameindex.rs` (MIT), Arke `index_service.rs` + overlay (AGPL) | High: search is instant from launch instead of re-walking every drive. The space scan's quick rescan can list only changed folders | **M-L** | Yes / no (internal; state the cache size in Settings) | Save the walk. At start, read `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL` (Win10 1709+) and list again only the folders it names. Fall back to the walk when the journal wrapped. |
| 6 | **Compact name index**: struct-of-arrays, each distinct name stored once, matched once | rustyfiles `nameindex.rs` (9 B/entry), Arke `index.rs` (8 B + columns), fx `fx-index` (MIT/Apache) | Medium: memory falls about 5×, and a query tests each distinct name once (490k names for 4.8M entries) | **M** | Yes / no | Do it together with #5, so the saved format is the compact one from the start. |
| 7 | **Quick Look viewers through Windows preview handlers** (Office, PDF, fonts...) hosted on their own STA thread, out of process | rustyfiles `preview_host.rs` + `look/` (MIT), `quicklook.rs` (hand-off to QL-Win) | High for the pending Quick Look feature: every format Explorer previews, for free | **M** | Yes / **needs approval** (part of the Quick Look design) | Video and images stay on trees' mpv/image path. Everything else goes to `IPreviewHandler` via `prevhost.exe`. |
| 8 | **Archives as folders, all pure Rust, RAR included** | rustyfiles `rf-archive` (MIT) on `zip` (MIT), `sevenz-rust2` (Apache), **`rarchive` (MIT, no UnRAR code)**, `hadris-iso` (MIT) | High: this settles the open licence question in perf-design.md. `unrar` carries the UnRAR licence; `rarchive` doesn't | **M-L** | Yes / **needs approval** (pending feature) | Read-only v1: zip, 7z, tar.*, rar, iso. Extract by drag-out later. |
| 9 | **Tidy rules with one-step undo**, using rustyfiles' safety model | rustyfiles `rf-core/organize/*` + `rf-win/organize.rs` (MIT) | Medium-high: a pending feature, with its hard parts already worked out | **M** | Yes / **needs approval** (pending feature) | Copy the safety rules exactly: recycle only, never overwrite, skip in-use and partial files. Preview the plan, then run it with one undo record. Automatic runs stay off by default. |
| 10 | **Parallel, crash-safe copy engine** on `CopyFile2` with a synced journal | rustyfiles `fastcopy.rs` + `journal.rs` (MIT) | High: 10,000 small files copy in 1.0 s, against 17 s in Explorer. trees copies one file at a time with `read`/`write`, so alternate data streams and some attributes are lost | **L** | Yes / **needs approval** (already listed as the next big perf item; conflict UI changes) | Start with `CopyFile2` per file (ADS, attributes and times come along), then the worker pool, then the journal and resume. |

Close behind:

- an on-disk thumbnail cache (rustyfiles `thumb_disk.rs`);
- the context menu in a separate process (Arke `shell_host.rs`), so a bad shell extension can't crash trees;
- "Who is using this folder?" via handle enumeration;
- an elevated MFT helper for the space scan;
- tags in an NTFS stream (glint);
- folder history from shadow copies (glint).

These are covered per peer below.

## The task-manager panel: does it fit trees?

**Partly.** "What has this file or folder open, and what is hammering the disk"
is a file-explorer question, because it answers why a delete, rename or eject
fails. A full Task Manager (CPU charts, services, startup apps) isn't, and
[hypertask](https://github.com/gelenmedya/hypertask) (MIT) and
[Argus](https://github.com/Ray-lea/Argus) (AGPL) already do it well. Suggested
scope, in order:

| Panel piece | Windows API | Admin? | How peers do it | Fits trees? / needs approval |
|---|---|---|---|---|
| **Who has this file open** | Restart Manager: `RmStartSession`, `RmRegisterResources`, `RmGetList`, `RmEndSession` | No | rustyfiles [`lockers.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/lockers.rs): a folder is asked about through its first 2,000 files, a few levels deep. hypertask [`filelock.rs`](https://github.com/gelenmedya/hypertask/blob/main/src/win/filelock.rs) walks a dropped folder up to 12,000 files or 15 s, doesn't follow junctions, and says when it stopped early. | **Yes**, S. Needs approval. |
| **Programs running from this folder** | The process list (`NtQuerySystemInformation(SystemProcessInformation)` or Toolhelp) plus `QueryFullProcessImageNameW` | No | rustyfiles [`folder_procs.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/folder_procs.rs) finds and ends them before removing a folder | **Yes**, S. Pairs with the row above. |
| **Who holds a *folder* open** (a terminal `cd`'d into it, a directory watch) | Every handle on the system: `NtQuerySystemInformation(SystemExtendedHandleInformation = 64)`, then `DuplicateHandle` and `GetFinalPathNameByHandleW` | For other users' and elevated processes, yes | The Restart Manager **can't see directory handles**, and those are the usual reason a folder won't rename or delete. rustyfiles [`holders.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/holders.rs) does it for its own processes only, and never asks a handle that isn't a disk file for its name, because a pipe in a blocking read can hang that call forever. Argus runs the scan from a privileged service in an isolated helper process ([privileged-service.md](https://github.com/Ray-lea/Argus/blob/main/docs/architecture/privileged-service.md)). | **Later**, M-L. Unelevated it only sees your own processes, which still covers the terminal case. Needs approval. |
| **I/O by process, right now** | `SystemProcessInformation`'s read/write transfer counts, one call for all processes with no handles | No | hypertask [`sysproc.rs`](https://github.com/gelenmedya/hypertask/blob/main/src/win/sysproc.rs) (once a second, an immutable snapshot, the UI only draws snapshots); Argus [process.md](https://github.com/Ray-lea/Argus/blob/main/docs/architecture/core/process.md); sysinfo's `disk_usage()` uses `GetProcessIoCounters` | **Maybe**, S-M. The counts include network and pipe I/O, not only disk, so label them "I/O". Needs approval. |
| **Disk I/O by process and by file** (Resource Monitor's Disk tab) | ETW, the kernel FileIo / `Microsoft-Windows-Kernel-File` provider, e.g. through `ferrisetw` (MIT/Apache) | Yes | hypertask uses ETW for per-process **network** ([`netetw.rs`](https://github.com/gelenmedya/hypertask/blob/main/src/win/netetw.rs)). It stops the session when the window closes, and stops one left behind by a crash at the next start. | **Park.** It needs admin and is a big surface. |
| **Per-drive activity** in the sidebar | `IOCTL_DISK_PERFORMANCE` per volume, or PDH counters | No | bottom [`disks/windows/bindings.rs`](https://github.com/ClementTsang/bottom/blob/main/src/collection/disks/windows/bindings.rs); hypertask [`pdh.rs`](https://github.com/gelenmedya/hypertask/blob/main/src/win/pdh.rs) | **Yes**, S, as a small read/write meter on drive rows. Needs approval. |

Three rules carry over from hypertask and Argus however much of this gets built:

- The collector runs on its own thread and publishes snapshots, and the
  channel holds only the newest one.
- Before ending a process, check its PID against its creation time, so a PID
  that was reused is never ended by mistake. Refuse critical system processes.
- Show stale data as stale.

A natural home in trees is the folder insights panel: a "Using this folder"
card, filled only on demand.

## Per-peer notes

### rustyfiles: Windows/macOS file manager (MIT, about 14k stars)

[github.com/gelenmedya/rustyfiles](https://github.com/gelenmedya/rustyfiles).
This is the peer perf-design.md is modelled on, and the richest source here.
It's written on GPUI. Every file starts with a "WHY / HOW" module comment, so
the code reads like a design doc.

| Idea | How they do it | Trees gains | Effort | Fits? / approval |
|---|---|---|---|---|
| Name index | [`nameindex.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/nameindex.rs): struct-of-arrays at 9 B/entry with a shared name table (13 MB instead of 94 MB of names). Matches each distinct name once, on all cores. A removed folder hides its subtree without touching it. Saved with folder file ids and the journal position. | Top 10 #5, #6 | M | Yes / no |
| Journal catch-up without admin | [`usn.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/usn.rs): `FSCTL_QUERY_USN_JOURNAL` on any volume handle, then `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL`, which leaves names out but keeps parent folder ids. The folders are listed again. | Top 10 #5 | M | Yes / no |
| MFT reader | [`mft.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/mft.rs): pure parsing, tested on records made by hand. Run by an optional elevated helper, never the app. [`diskusage.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/diskusage.rs) builds the disk-usage tree from the MFT on hard disks and falls back to the walk. | Space scan of C: in seconds, a big win on HDDs | L | Yes / **approval** (elevation) |
| Disk-usage tree layout | `diskusage.rs`: about 60 B per entry, ids reserved per folder so a parent's id is always smaller, and one backwards pass sums every total with no recursion | A leaner `space::scan::Node` (today `String` names, a `Vec` of children) | M | Yes / no |
| Copy engine | [`fastcopy.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/fastcopy.rs): `CopyFile2` on many threads, small files spread across folders (~3,400/s in one folder against ~6,500/s spread), big files first, unbuffered over a size limit. "Replace" copies to a temporary name and swaps it in. A synced journal is written before the first byte, so a crash resumes. Links, junctions and in-use files are left to the shell engine. | Top 10 #10 | L | Yes / **approval** |
| Crash-safe journal | [`journal.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/journal.rs): one `crc32<TAB>fields` line per record. A torn line and everything after it is ignored. Opened without write sharing, so a running job and an interrupted one can be told apart. | The undo journal that tidy rules and bulk ops need | S | Yes / no |
| Fast recycle | [`fastrecycle.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/fastrecycle.rs): one rename into `X:\$Recycle.Bin\<SID>\$R…` plus a `$I` record (format documented in the file). Only on fixed NTFS with the bin on and room in it; files in use and cloud placeholders go to the shell. | Top 10 #4 | M | Yes / **approval** |
| Recycle Bin view and undo | [`recycle.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/recycle.rs): undoes its own deletes by moving `$R` back and removing `$I`, because the shell's "undelete" verb could hang forever (their issue 571) | Robust undo for trees' Recycle | S-M | Yes / no |
| Lockers | [`lockers.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/lockers.rs): Restart Manager, folders asked about through their first 2,000 files | Top 10 #1 | S | Yes / **approval** |
| Duplicates | [`duplicates.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/duplicates.rs): size, then a BLAKE3 of the first 64 KB, then the full BLAKE3. Hard links count as one file, placeholders and reparse points are skipped, changed files are skipped and counted. Below-normal priority, one reader on a spinning disk and four elsewhere. | Top 10 #3 | S-M | Yes / light |
| Thumbnail disk cache | [`thumb_disk.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/thumb_disk.rs): JPEG q85, or QOI with alpha. The key hashes path, size, mtime, requested size and kind, and the full key is stored inside, so a collision is a miss. Writes go to a temporary name and are renamed, and the cache has a size cap. A hit costs 0.18 ms. | Instant video frames and folder faces on revisit (Explorer's cache already covers shell thumbnails) | S-M | Yes / no |
| Preview handlers | [`preview_host.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/preview_host.rs): `IPreviewHandler` in `prevhost.exe` (`CLSCTX_LOCAL_SERVER`) on a dedicated STA thread, with the host window hidden during `Unload`/`DoPreview` to avoid deadlocks (their issue 471) | Top 10 #7 | M | Yes / **approval** |
| QuickLook hand-off | [`quicklook.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-app/src/quicklook.rs): one line, `Toggle\|path`, on QL-Win's named pipe | Cheap "use QuickLook if installed" option | S | Yes / **approval** |
| Archives | [`rf-archive/src/lib.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-archive/src/lib.rs): zip, 7z, tar.*, gz/xz/zst/bz2, rar 1.5-5, iso/udf, split volumes, with a format table of what reads and writes. RAR comes through [rarchive](https://github.com/gelenmedya/rarchive) (MIT, pure Rust, "no UnRAR"). | Top 10 #8 | M-L | Yes / **approval** |
| Folder organizer | [`rf-core/src/organize/`](https://github.com/gelenmedya/rustyfiles/tree/main/crates/rf-core/src/organize): a pure engine (rule, plan, safety, store). The hands are in [`rf-win/src/organize.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/organize.rs). Rules match name patterns, extensions, size and age, and act through templates like `Pictures\{year}\{month}`. Rules are saved as versioned JSON through a temporary file, and a broken file is renamed aside, never replaced with an empty list. | Top 10 #9 | M | Yes / **approval** |
| Folder sizes from Everything | [`everything.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-win/src/everything.rs): when Everything 1.4/1.5 runs and indexes sizes, one `WM_COPYDATA` query per folder listing | Free folder-size column for Everything users | S | Optional / **approval** |
| Built-in speed test | [`bench.rs`](https://github.com/gelenmedya/rustyfiles/blob/main/crates/rf-app/src/bench.rs): Settings › Speed test measures rustyfiles against other file managers on *your* PC, in a fresh process with its own settings | The "published comparison" pending in perf-design.md, made verifiable | M | Yes / **approval** |

Lesson beyond code: Defender flags the unsigned build as `Wacatac.B!ml`.
rustyfiles replaced Velopack's launcher with its own and applied to SignPath
Foundation for free signing ([issue 1200](https://github.com/gelenmedya/rustyfiles/issues/1200)).
trees ships an unsigned Inno Setup installer, so the same will happen.

### hypertask: rustyfiles' task manager (MIT)

[github.com/gelenmedya/hypertask](https://github.com/gelenmedya/hypertask). It's
the cleanest reference for the panel above:

- [`collector.rs`](https://github.com/gelenmedya/hypertask/blob/main/src/collector.rs)
  is a single collector thread. The snapshot channel holds one value.
- [`blocking.rs`](https://github.com/gelenmedya/hypertask/blob/main/src/blocking.rs)
  gives each blocking call (end process, UAC) a short-lived thread, so a hang
  ties up only that thread.
- The measured budget is 0.15 % CPU and 58 MB.
- Its "Who is using this file?" covers drop-a-file-or-folder too, with the limits
  stated in the UI.

Trees gains the panel recipe, all borrowable. Effort S-M per piece.

### Arke: Windows file explorer (AGPL-3.0, about 17k stars)

[github.com/Koimsurai/Arke](https://github.com/Koimsurai/Arke). Same license
family as the plan for trees, so its code can be borrowed outright once trees
is AGPL.

| Idea | How | Trees gains | Effort | Fits? / approval |
|---|---|---|---|---|
| Whole-PC index without admin | [`index.rs`](https://github.com/Koimsurai/Arke/blob/main/crates/core/src/index.rs): a parallel walk, a hard disk walked by one depth-first thread, nodes of 8 bytes (parent, flags, name offset) plus size/mtime columns, and a distinct-name pool with a char mask that rejects most names with one AND. Matching uses `nucleo` (MPL-2.0). Only the winners get full paths. | Top 10 #6, plus fuzzy search | M | Yes / no (fuzzy matching changes results: light approval) |
| Index service | [`index_service.rs`](https://github.com/Koimsurai/Arke/blob/main/crates/core/src/index_service.rs): load the saved index first (a few hundred ms). Changes go to an [overlay](https://github.com/Koimsurai/Arke/blob/main/crates/core/src/index/overlay.rs) that checkpoints save and that merges into a new index without walking again. Rebuilds happen on watch overflow, and every rebuild logs its reason. | Top 10 #5 | M | Yes / no |
| Folder sizes from the index | `Index::child_dir_sizes`: one pass over the nodes sums the files under each subfolder | The folder-size column in NEXT-trees.md, without walking | S once #5 exists | Yes / already decided |
| Context menu out of process | [`shell_host.rs`](https://github.com/Koimsurai/Arke/blob/main/crates/app/src/shell_host.rs): `arke.exe --shell-host`, a warm spare host, a stuck host killed after a timeout, slow submenus learned and filled late, a host that ran a command retired | A buggy shell extension can no longer crash or hang trees (`shell.rs` loads them in-process today) | L | Yes / no |
| Fast recycle | 20,000 files in 0.2 s, the number rustyfiles' fast path matched | Top 10 #4 | M | Yes / approval |

### glint: Windows file explorer (MIT)

[github.com/shadijhade/glint](https://github.com/shadijhade/glint).

| Idea | How | Trees gains | Effort | Fits? / approval |
|---|---|---|---|---|
| Hover prefetch | [`explorer/nav/prefetch.rs`](https://github.com/shadijhade/glint/blob/master/crates/glint-explorer/src/explorer/nav/prefetch.rs) | Top 10 #2 | S | Yes / no |
| MFT service | [`glint-index/src/service.rs`](https://github.com/shadijhade/glint/blob/master/crates/glint-index/src/service.rs): an optional Windows service reads each NTFS drive's MFT once and follows the journal. It has fuzz targets for MFT records. | The elevated path for instant search and space scans | L | Yes / **approval** (installs a service) |
| Tags inside the file | [`glint-core/src/tags.rs`](https://github.com/shadijhade/glint/blob/master/crates/glint-core/src/tags.rs): an NTFS stream, `file:glint.tags`. It survives renames, moves and shell copies, the MFT pass reads it for free, and it leaves dates alone. FAT/exFAT can't hold it. | An option for trees' tags, which live in `labels.db` (shared with scrub, keyed by content hash). Streams would survive moves *outside* trees. | M | Maybe / **approval** (changes where tags live; scrub must agree) |
| Folder history | [`shadow.rs`](https://github.com/shadijhade/glint/blob/master/crates/glint-index/src/shadow.rs) finds shadow copies without admin by device name. [`history.rs`](https://github.com/shadijhade/glint/blob/master/crates/glint-index/src/history.rs) keeps 30 days of renames, moves and deletes from the journal, filtering out programs' own scratch activity. | "Where did my file go?" and restore from restore points | L | Maybe / **approval** |
| Content search | Bundles ripgrep and fd, and shows content hits as rows with the matching lines | `content:` filter token | M | Yes / **approval** |

### fx: Windows explorer on egui (MIT OR Apache-2.0)

[github.com/tylerundefined/fx](https://github.com/tylerundefined/fx). The
closest tech match: eframe 0.34 against trees' 0.31.

- [`fx-index/src/mft.rs`](https://github.com/tylerundefined/fx/blob/main/crates/fx-index/src/mft.rs)
  enumerates the MFT through `FSCTL_ENUM_USN_DATA` and probes whether elevation
  is available.
- [`usn.rs`](https://github.com/tylerundefined/fx/blob/main/crates/fx-index/src/usn.rs)
  tails the journal once a second, under a brief write lock.
- [`lib.rs`](https://github.com/tylerundefined/fx/blob/main/crates/fx-index/src/lib.rs)
  uses a column store with a single name arena, and tombstones deletes so result
  indices held by a search stay valid.

It's small and readable: the best place to copy egui-side patterns from (for
example, how it keeps shell work on its own worker). Effort to borrow the index:
M. Fits / no approval.

### goz: Everything-style search engine (MIT)

[github.com/mustafaahci/goz](https://github.com/mustafaahci/goz). An elevated
service (`gozd.exe`) owns the index and serves queries over a named pipe to an
unelevated client. It speaks Everything's search syntax (`size:`, `dm:`, `ext:`,
`child:`, `ancestor:`) and reports per-volume state (in sync, indexing,
rescanning, offline), flagging results as incomplete until every volume is in.
Trees gains a model for an optional "fast index" helper and an honest
"incomplete results" state for This PC search (S on its own). Fits /
**approval** for the service.

### rust-dirstat and ncdu-win-qt: disk-usage analyzers (MIT)

[rust-dirstat](https://github.com/joreeves/rust-dirstat) reads the MFT when
elevated and walks otherwise. It fills the tree and map *while* scanning, scans
several drives into one view, and **compares two drives or folders** (for
example a disk and its backup) by path and size. It also exports CSV/JSON.
[ncdu-win-qt](https://github.com/xiaodingfeng/ncdu-win-qt) (Tauri) has a similar
MFT fast scan. Trees gains "Compare with...", a natural extension of "what
changed since the last scan". Effort M. Fits / **approval**.

### Spacedrive: cross-platform explorer and virtual filesystem (Apache-2.0)

[github.com/spacedriveapp/spacedrive](https://github.com/spacedriveapp/spacedrive).

- **Sampled content id**
  ([`domain/content_identity.rs`](https://github.com/spacedriveapp/spacedrive/blob/main/core/src/domain/content_identity.rs),
  [`ops/indexing/content_identity.rs`](https://github.com/spacedriveapp/spacedrive/blob/main/core/src/ops/indexing/content_identity.rs)):
  BLAKE3 over 4 samples of 10 KB for files over 100 KB, or the whole file when
  smaller. It groups candidates only. Their rule: "never delete one copy of two
  on the strength of a guess". The full hash comes before anything destructive.
  This is the tier trees' labels/x3s1 hash and duplicates could share. S.
- **Rename pairing on Windows**
  ([`fs-watcher/src/platform/windows.rs`](https://github.com/spacedriveapp/spacedrive/blob/main/crates/fs-watcher/src/platform/windows.rs)):
  `notify` forwards `RENAMED_OLD_NAME` and `RENAMED_NEW_NAME` as two unpaired
  events, so Spacedrive pairs them. An old name with no new name is a removal; a
  new name alone is a creation. A delete plus a create is never guessed into a
  rename. Trees gains selection and labels that follow a rename seen by the
  watcher. S. Fits / no.
- Its sync engine and "virtual distributed filesystem" are out of scope.

### czkawka and krokiet: duplicates and cleanup (core MIT, krokiet GPL-3.0)

[github.com/qarmin/czkawka](https://github.com/qarmin/czkawka).
`czkawka_core` is MIT, while the `krokiet` GUI is GPL-3.0-only. Tools in
[`czkawka_core/src/tools`](https://github.com/qarmin/czkawka/tree/master/czkawka_core/src/tools)
worth adding to trees' cleanup ideas:

- **Hash cache:** duplicates hashed with BLAKE3 or xxh3, cached across scans.
- **Similar images:** perceptual hashes (`image_hasher`, MIT/Apache) in a
  BK-tree.
- **Similar videos:** `vid_dup_finder_lib` (MIT/Apache, needs ffmpeg).
- **Small cleanup finders:** empty folders, broken files, invalid symlinks, and
  bad extensions (content doesn't match the extension).

Trees gains a richer cleanup screen. Similar videos fits a video-first explorer
especially well. Effort M each. Fits / **approval**.

### dua-cli, dust, diskus: disk usage CLIs

- [dua-cli](https://github.com/Byron/dua-cli) (MIT): an interactive mode where
  you **mark items anywhere in the tree, review the list, then delete or trash
  them in one go**. It moved its walker into `dua-core`
  ([jwalk](https://crates.io/crates/jwalk) now says "use dua-core instead") and
  its trash code into its own `dua-trash` crate when `trash` went unmaintained.
  Trees gains a "reclaim basket" on the space screens: collect from several
  views, review, recycle once. S-M. **Approval**.
- [dust](https://github.com/bootandy/dust) (Apache-2.0): a tree with inline
  percentage bars, apparent versus disk size, and hard links counted once. Trees
  already does most of this. The hard-link rule is worth checking in
  `space/scan.rs`. S.
- [diskus](https://github.com/sharkdp/diskus) (MIT/Apache): a minimal parallel
  walker with honest benchmarks against `du`. It's a template for the pending
  "published comparison". S.

### yazi: terminal file manager (MIT, about 44k stars)

[github.com/sxyazi/yazi](https://github.com/sxyazi/yazi). It's async on tokio,
with a task scheduler
([`yazi-scheduler`](https://github.com/sxyazi/yazi/tree/main/yazi-scheduler/src))
that keeps separate worker pools for file ops, plugins, sizes and processes,
each with LOW / NORMAL / HIGH priority.
[Preset plugins](https://github.com/sxyazi/yazi/tree/main/yazi-plugin/preset/plugins)
come in three kinds:

- **fetchers** fill in mime types lazily;
- **preloaders** make preview images ahead of the cursor and cache them on disk;
- **previewers** draw them.

Trees gains one prioritized job pool instead of ad-hoc threads (thumbnails,
faces, folder counts, search, previews), so the item under the pointer always
wins. M. Fits / no.

### broot, xplr, joshuto, lf: other terminal explorers

- [broot](https://github.com/Canop/broot) (MIT): a tree that **fits the screen**,
  showing a few children per folder plus "N more", and fuzzy-filters the whole
  tree while keeping the hierarchy visible. It also has a staging area for
  multi-folder selections, verbs, and git status. Trees gains the "fit the tree
  to the window" idea for the tree map's list view and for "Open the whole
  subtree". M. **Approval**.
- [xplr](https://github.com/sayanarijit/xplr) (MIT): every action is a message,
  and modes and keys are Lua config. It's a reference if trees ever gets user
  scripting. Low priority.
- [joshuto](https://github.com/kamiyaa/joshuto) (**LGPL-3.0**: borrowable into
  an AGPL trees, not into a permissive one) and [lf](https://github.com/gokcehan/lf)
  (Go, MIT): Miller columns. UX reference only.

### kiorg: egui file manager (MIT)

[github.com/houqp/kiorg](https://github.com/houqp/kiorg). A second egui
codebase: previews for code (syntax highlighting), PDF, epub and video, a
zoxide-like fuzzy "teleport" to frequent folders, and undo/redo. Trees gains a
"teleport" (type a few letters, jump to a frecent folder) that fits the search
box. S-M. **Approval**.

### Files (files.community): C#, UX reference only (MIT)

[github.com/files-community/Files](https://github.com/files-community/Files).
Not Rust, but the most polished open Explorer replacement. UX worth studying:

- the Omnibar (the address bar doubles as a command palette);
- column (Miller) layout;
- dual pane;
- a Shelf for collecting files across folders;
- a Status Center for running operations;
- a git branch and status bar.

Trees gains a command palette on Ctrl+Shift+P (every menu item is already
listed with its shortcut) and a shelf. S-M each. **Approval**.

### bottom, zenith, sysinfo: system monitors (MIT)

- [bottom](https://github.com/ClementTsang/bottom) gets Windows processes from
  sysinfo ([`processes/windows.rs`](https://github.com/ClementTsang/bottom/blob/main/src/collection/processes/windows.rs))
  and per-volume I/O from `IOCTL_DISK_PERFORMANCE`
  ([`disks/windows/bindings.rs`](https://github.com/ClementTsang/bottom/blob/main/src/collection/disks/windows/bindings.rs)).
- [zenith](https://github.com/bvaisvil/zenith) has zoomable history charts saved
  to disk.
- [sysinfo](https://github.com/GuillaumeGomez/sysinfo), already a trees
  dependency with only the `disk` feature, has a `system` feature that gives
  processes. Its Windows `disk_usage()` is `GetProcessIoCounters`
  ([`windows/process.rs`](https://github.com/GuillaumeGomez/sysinfo/blob/main/src/windows/process.rs)),
  one handle per process.

Trees gains the cheapest route to an "I/O now" list, by turning on the feature.
hypertask's single `SystemProcessInformation` call is lighter. S. **Approval**.

### Argus: Windows task manager (AGPL-3.0, about 24k stars)

[github.com/Ray-lea/Argus](https://github.com/Ray-lea/Argus), in Chinese.

- [process.md](https://github.com/Ray-lea/Argus/blob/main/docs/architecture/core/process.md)
  covers one `SystemProcessInformation` per sample, a lighter
  `SystemBasicProcessInformation` roster, and PID reuse checked by birth time.
  Optional columns are only built when shown (8 ms against 11-14 ms per
  snapshot).
- A [privileged service](https://github.com/Ray-lea/Argus/blob/main/docs/architecture/privileged-service.md)
  does the admin-only work: ETW network, full per-process disk counters, and
  file-handle scans in an isolated helper.
- It keeps 30 days of history.

Trees gains the reference design if folder-handle scanning (the panel table) is
ever built. L. **Approval**.

### WinRust: Windows shell replacement (Apache-2.0)

[github.com/Lemxy/WinRust](https://github.com/Lemxy/WinRust). Taskbar, file
manager, NTFS search and task manager in one. It disables Windows Search and can
replace Explorer as the shell, so it is too invasive to copy. The lesson worth
keeping: every system value is saved before it's changed and put back on
uninstall. That applies if trees ever offers "open folders in trees instead of
Explorer". No code to take.

## Crates worth knowing

| Crate | License | Use in trees |
|---|---|---|
| [`restart-manager`](https://crates.io/crates/restart-manager) | MIT OR Apache-2.0 | #1, or call the API through the `windows` crate directly (add `Win32_System_RestartManager`) |
| [`blake3`](https://crates.io/crates/blake3) | CC0 / Apache-2.0 | #3. trees' xxh3 is fine for the 64 KB tier; BLAKE3 for the full-file tier |
| [`usn-journal-rs`](https://crates.io/crates/usn-journal-rs) | MIT | #5, if not hand-rolled like rustyfiles |
| [`ntfs-reader`](https://crates.io/crates/ntfs-reader), [`mft`](https://crates.io/crates/mft), [`ntfs`](https://crates.io/crates/ntfs) | MIT / Apache | the elevated MFT helper |
| [`rarchive`](https://crates.io/crates/rarchive), [`zip`](https://crates.io/crates/zip), [`sevenz-rust2`](https://crates.io/crates/sevenz-rust2), [`hadris-iso`](https://crates.io/crates/hadris-iso) | MIT / Apache | #8. Avoid [`unrar`](https://crates.io/crates/unrar): it bundles UnRAR source under the UnRAR licence |
| [`nucleo-matcher`](https://crates.io/crates/nucleo-matcher) | MPL-2.0 | fuzzy search (AGPL-compatible) |
| [`ferrisetw`](https://crates.io/crates/ferrisetw) | MIT OR Apache-2.0 | ETW, only if the disk-by-file panel is ever built |
| [`image_hasher`](https://crates.io/crates/image_hasher), [`vid_dup_finder_lib`](https://crates.io/crates/vid_dup_finder_lib) | MIT OR Apache-2.0 | similar images and videos |
| [`notify-debouncer-full`](https://crates.io/crates/notify-debouncer-full) | MIT OR Apache-2.0 | debounced watcher events with rename tracking (an alternative to pairing by hand) |
| [`trash`](https://crates.io/crates/trash) | MIT | **unmaintained** since 5.4.2. Replace it (#4) |

## Method and caveats

- READMEs, module docs and the relevant source were read through the GitHub API
  on 2026-12-17. Star counts are from that day.
- Every speed figure is the peer's own claim on its own machine. None was
  reproduced here.
- "Sees every user's processes" for the Restart Manager is claimed by rustyfiles
  and contradicted by hypertask (unelevated, other users' and elevated processes
  are not visible). Test on Windows before the UI promises either.
- Several peers are weeks old and moving fast. Pin a commit when borrowing, and
  copy the notice with the code.
