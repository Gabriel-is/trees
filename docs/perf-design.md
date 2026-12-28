# Performance design: big folders that open instantly

Status: **bites 1-6 and 8 built (stacked PRs)** for the performance bites below. The
user-facing features at the end are **awaiting approval**; they're design
notes only.

## Why

[Rusty Files](https://github.com/gelenmedya/rustyfiles) (MIT) opens a
100,000-file folder in about 0.1 s and never freezes, because:

1. many small I/O operations run in parallel and in batches
2. no I/O or heavy work runs on the UI thread, and results stream in
3. lists are virtualized, and metadata loads lazily (names first)
4. per-item memory stays lean
5. it publishes honest benchmarks

trees already does some of this. The details and grid views draw only
visible rows (`show_viewport`). Listing, thumbnails, folder summaries, search
and the disk scan run on worker threads, and the scan and search walk on
rayon/16 threads. The gaps are what happens **when a listing lands**: that
work all runs on the UI thread.

## How it's measured

`src/perfbench.rs` is test-only, so nothing in it ships:

```
cargo test --release perfbench -- --ignored --nocapture --test-threads=1
```

- Fixtures are folders of 10,000 and 100,000 empty files with realistic
  names (episodes, camera photos, numbered documents, 1 folder in 50). They
  live under `TREES_BENCH_ROOT`, by default the temp folder, and are reused,
  so the numbers are warm-cache.
- `list` is `entries::list_dir` alone, the part that runs on the worker.
- `open` is `Tab::go` until the listing is ready to draw.
- `ui-block` is the longest single `Tab::poll` call, which is how long the
  window stops repainting. `reload` is the same measured on a watcher refresh
  of the same folder, which also diffs against the old listing.
- `heap` is the bytes a listing keeps allocated, counted by a test-only
  global allocator. It is **not** whole-process memory.
- Sorting 100k in-memory entries is timed for each sort key.
- Search simulates 100k results arriving in 100 batches. It reports the total
  and the worst UI time spent merging them.

Not measured yet: whole-process memory with the window open, cold-cache
opens (Windows can't easily drop its file cache), and paint time per frame.
These are listed as follow-ups.

## Baseline (main at b4b08e9)

Windows 11, i7-11700KF, 32 GB, NVMe SSD, release build:

| | 10k files | 100k files |
|---|---|---|
| list (worker) | 21.9 ms | 211.7 ms |
| open | 55.3 ms | 594.0 ms |
| **ui-block** (window frozen) | 31.0 ms | **392.1 ms** |
| ui-block on watcher reload | 51.4 ms | **588.6 ms** |
| heap | 3.3 MB (334 B/entry) | 29.7 MB (297 B/entry) |

| 100k entries | time |
|---|---|
| sort by Name | 483 ms |
| sort by Type | **1,492 ms** |
| sort by Modified | 26.5 ms |
| sort by Size | 31.7 ms |
| search, 100k results in 100 batches | **4,748 ms total UI time**, worst batch 98.8 ms |

`Entry` is 120 bytes inline. Rusty Files' own claim is 0.1 s and 52 MB for
the whole app on its developer's PC. That isn't comparable machine-for-machine,
but it is the bar.

What the numbers say:
- **Sorting is the biggest cost.** `natural_cmp` lower-cases one char at a
  time and allocates a `String` for every digit run, on every comparison
  (about 1.7M comparisons for 100k). Sorting by Type formats two type labels
  per comparison.
- **The sort runs on the UI thread**, in `Tab::poll`, along with the watcher
  diff (two hash maps of every path) and a `HashSet` clone of every path for
  keeping the selection.
- **Search re-sorts everything for every batch**: 100 batches × a full
  natural sort of the growing list.

## After bites 2-6 (same machine, same benchmarks)

Medians from two runs at the tip of the stack. Machine load was not
controlled; the PC was ~40% busy with other work during some runs.

| | before | after |
|---|---|---|
| 100k folder: **ui-block** (window frozen) | 392.1 ms | **1.7 ms** |
| 100k folder: ui-block on watcher reload | 588.6 ms | 2.3 ms |
| 100k folder: open | 594.0 ms | 236 ms |
| 100k folder: list (worker) | 190 ms (std) | 157 ms |
| 10k folder: open / ui-block | 55.3 / 31.0 ms | 23.9 / 0.2 ms |
| sort 100k by Name / Type | 483 / 1,492 ms | 98 / 148 ms (now off the UI thread) |
| search, 100k results: UI total / worst batch | 4,748 / 98.8 ms | 873 / 11.9 ms |
| extra-column sort, 100k rows, per frame | 56.2 ms | 3.1 ms |
| heap per listing | 297 B/entry | 297 B/entry (unchanged; bite 7) |

Where trees is still **not** at Rusty Files' bar: a 100k folder opens in
~0.24 s, not 0.1 s. Reading the folder is ~157 ms of that, and it's mostly
the file system's own enumeration. Sorting is ~80 ms. The next steps there
are streaming the first screenful before the sort finishes and a cached
sort key per entry. Memory is unchanged.

## Bites, in order

Each bite is one branch and one PR, stacked on the previous one, with its
before/after from `perfbench`.

1. **Benchmarks + this note.** The harness above, so every later PR shows
   its numbers.
2. **Allocation-free natural sort.** Compare names without allocating: an
   ASCII fast path, digit runs compared in place, and a type label computed
   once per entry (a cached key) instead of once per comparison. Unit tests
   pin the order to the old comparator on the fixture names.
3. **Listing work off the UI thread.** The worker that reads the folder also
   sorts it and diffs it against the previous listing. It diffs a compact
   (path hash, modified) fingerprint, not every path. `poll` only swaps the
   result in. The selection is kept without cloning every path. Target:
   ui-block under 5 ms at 100k.
4. **Search results merge, not re-sort.** Sort each batch off the UI thread
   and merge it into the sorted list in one linear pass. Target: total UI
   time well under 1 s for 100k results, and no batch over one frame (16 ms).
5. **Extra folder columns: no per-frame clones.** `apply_extra_sort` clones
   every visible entry on every frame before checking whether anything
   changed. Use indices instead.
6. **Faster Windows listing.** Use `FindFirstFileExW(FindExInfoBasic,
   FIND_FIRST_EX_LARGE_FETCH)`, which skips 8.3 short names and fetches
   bigger buffers, and build each `Entry` straight from `WIN32_FIND_DATAW`
   with fewer allocations. Target: list 100k under 100 ms.
7. **Leaner `Entry`.** Measure where the ~300 B/entry goes: `PathBuf` +
   `name` + `ext` are three heap allocations. Candidates are a shared parent
   path, an inline extension, and dropping `created` from listings. This is a
   wide refactor, since `Entry.path` is used everywhere, so it comes last and
   only if the numbers justify it.
8. **Benchmark in CI.** Run `perfbench` on the Windows runner and print the
   table in the job summary, so regressions show up. Hosted runners are noisy,
   so it reports and doesn't gate.

Out of scope here: bulk copy/move/delete on a worker pool, which is Rusty
Files' `fastcopy.rs` approach. `fileops.rs` already copies on a worker
thread, but one file at a time. A parallel copy engine is the next big
performance item after the folder-open path. It needs its own design for
cancellation, undo journaling and progress.

## Features (awaiting approval, not being built)

These are user-facing, so each needs an approved design before Build:

- **Quick Look.** Space previews the selected file in a large overlay,
  including video playback through the existing mpv path, and Esc closes it.
  Open question: Space currently plays/pauses in the preview pane. Should
  Quick Look take Space and move play/pause to K?
- **Archives as folders.** Browse zip (and later 7z/rar) like a directory,
  read-only at first. Open questions: which crate (`zip` is MIT/Apache; rar
  needs `unrar`, whose licence isn't AGPL-compatible) and whether extracting
  by drag-out is in v1.
- **Rules that tidy a folder, with undo.** For example, "Downloads: move
  installers older than 30 days to Recycle Bin". Every bulk operation is
  journaled and reversible. Open questions: how rules are written (UI or
  filter tokens, which the search box already has), when they run (manually
  only at first?), and where the journal lives.
- **Published comparison** against Explorer and `du`/WinDirStat for the disk
  scan, with the machine stated and where trees is *not* faster.
