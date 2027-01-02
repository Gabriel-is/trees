//! The toBe shared label store (`labels.db`), shared with scrub.
//!
//! scrub owns the schema and is the only app that migrates it. Trees creates the
//! db only when it is missing (v1 DDL) and opens it read-only when its version
//! is newer than [`KNOWN_VERSION`]. Spec: scrub's `shared-store-v1.md`.
//!
//! Private (PIN-gated) content never reaches this db; scrub filters it, and
//! Trees has no way to see gated items, so it never writes them either.
//!
//! Faces are read-only here: scrub detects and names them; Trees shows who is in
//! a file and finds files by person.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

pub const KNOWN_VERSION: i64 = 1;
const CHUNK: u64 = 64 * 1024;
/// How stale `path_cache.seen` may get before a cache hit refreshes it (seconds).
const SEEN_EVERY: i64 = 24 * 3600;

/// `TOBE_SHARED_DIR`, else `%LOCALAPPDATA%\toBe\shared` (macOS: Application Support).
pub fn shared_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("TOBE_SHARED_DIR") {
        return PathBuf::from(d);
    }
    dirs::data_local_dir().unwrap_or_else(std::env::temp_dir).join("toBe").join("shared")
}

pub fn db_path() -> PathBuf {
    shared_dir().join("labels.db")
}

pub fn changed_path() -> PathBuf {
    shared_dir().join("labels.db.changed")
}

const DDL_V1: &str = r#"
CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS path_cache (
  path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
  h TEXT NOT NULL, seen INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS path_cache_h ON path_cache(h);
CREATE TABLE IF NOT EXISTS people (
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, created INTEGER NOT NULL, updated INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS person_aliases (
  person_id INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
  alias TEXT NOT NULL, alias_fold TEXT NOT NULL,
  PRIMARY KEY (person_id, alias_fold)
);
CREATE INDEX IF NOT EXISTS person_aliases_fold ON person_aliases(alias_fold);
CREATE TABLE IF NOT EXISTS faces (
  id INTEGER PRIMARY KEY, h TEXT NOT NULL,
  x INTEGER NOT NULL, y INTEGER NOT NULL, w INTEGER NOT NULL, hgt INTEGER NOT NULL,
  t_ms INTEGER NOT NULL DEFAULT -1,
  person_id INTEGER REFERENCES people(id) ON DELETE SET NULL,
  not_person_id INTEGER REFERENCES people(id) ON DELETE CASCADE,
  source TEXT NOT NULL, updated INTEGER NOT NULL,
  UNIQUE (h, t_ms, x, y, w, hgt)
);
CREATE INDEX IF NOT EXISTS faces_person ON faces(person_id);
CREATE TABLE IF NOT EXISTS events (
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, start_ts INTEGER, end_ts INTEGER,
  lat REAL, lon REAL, kind TEXT, artist TEXT, venue TEXT, updated INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS file_events (
  h TEXT NOT NULL, event_id INTEGER NOT NULL REFERENCES events(id) ON DELETE CASCADE,
  PRIMARY KEY (h, event_id)
);
CREATE TABLE IF NOT EXISTS tags (
  id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE COLLATE NOCASE, color TEXT
);
CREATE TABLE IF NOT EXISTS file_tags (
  h TEXT NOT NULL, tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
  PRIMARY KEY (h, tag_id)
);
CREATE INDEX IF NOT EXISTS file_tags_tag ON file_tags(tag_id);
CREATE TABLE IF NOT EXISTS favorites (h TEXT PRIMARY KEY, added INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS path_tags (
  path TEXT NOT NULL, tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
  PRIMARY KEY (path, tag_id)
);
INSERT INTO schema_version (version) SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM schema_version);
"#;

fn unix_s() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `x3s1:<32 hex>`: xxh3-128 over size (u64 LE) + first/middle/last 64 KiB,
/// or the whole file when it is 192 KiB or less.
pub fn hash_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let size = f.metadata()?.len();
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(&size.to_le_bytes());
    if size <= 3 * CHUNK {
        let mut buf = Vec::with_capacity(size as usize);
        f.read_to_end(&mut buf)?;
        h.update(&buf);
    } else {
        let mut buf = vec![0u8; CHUNK as usize];
        for off in [0, size / 2 - CHUNK / 2, size - CHUNK] {
            f.seek(SeekFrom::Start(off))?;
            f.read_exact(&mut buf)?;
            h.update(&buf);
        }
    }
    Ok(format!("x3s1:{:032x}", h.digest128()))
}

/// The path_cache key: absolute, backslashes on Windows, case-folded on Windows
/// (paths there are case-insensitive; see the schema review with scrub).
pub fn norm_path(path: &Path) -> String {
    let p = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let s = p.to_string_lossy().into_owned();
    if cfg!(windows) {
        s.replace('/', "\\").to_lowercase()
    } else {
        s
    }
}

/// `path` as it is on disk (real letter case, no `\\?\`), or None if it's gone.
/// This goes wherever the path leads. For one that was kept: `kept_path`.
pub fn real_path(path: &Path) -> Option<PathBuf> {
    let c = std::fs::canonicalize(path).ok()?;
    let s = c.to_string_lossy();
    Some(match s.strip_prefix(r"\\?\UNC\") {
        Some(rest) => PathBuf::from(format!(r"\\{rest}")),
        None => s.strip_prefix(r"\\?\").map(PathBuf::from).unwrap_or_else(|| c.clone()),
    })
}

/// The same for a path from the store, which keeps them lowercased on Windows.
/// None too if a link on this PC leads it to another computer by now: nobody
/// went there. One that names a computer was there when it was labelled.
pub fn kept_path(path: &Path) -> Option<PathBuf> {
    if !crate::links::elsewhere(path) && crate::links::lead_away(path) {
        return None;
    }
    real_path(path)
}

/// Lowercase with common Latin diacritics stripped, for alias lookups.
pub fn fold(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' => 'a',
            'ç' | 'č' | 'ć' => 'c',
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ě' => 'e',
            'ì' | 'í' | 'î' | 'ï' | 'ī' => 'i',
            'ñ' | 'ń' | 'ň' => 'n',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' => 'o',
            'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' => 'u',
            'ý' | 'ÿ' => 'y',
            'š' | 'ś' => 's',
            'ž' | 'ź' | 'ż' => 'z',
            'ř' => 'r',
            'ł' => 'l',
            c => c,
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tag {
    pub id: i64,
    pub name: String,
    pub color: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Person {
    pub id: i64,
    pub name: String,
    pub aliases: Vec<String>,
}

/// One face box: 0..10000 of the image; `t_ms` -1 for photos.
#[derive(Debug, Clone, PartialEq)]
pub struct Face {
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub hgt: i64,
    pub t_ms: i64,
    pub person: Option<(i64, String)>,
}

/// Why [`Labels::hash_for`] won't read a file: it's in the cloud, not here.
#[derive(Debug)]
pub struct OnlineOnly(pub PathBuf);

impl std::fmt::Display for OnlineOnly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is online only (in the cloud, not on this computer). Open it once to download it, then try again", self.0.display())
    }
}

impl std::error::Error for OnlineOnly {}

pub struct Labels {
    conn: Connection,
    read_only: bool,
}

impl Labels {
    /// Open (or create, if missing) the shared db at [`db_path`].
    pub fn open() -> Result<Self> {
        Self::open_at(&db_path())
    }

    pub fn open_at(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_millis(8000))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        let has_version: bool = conn
            .query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name='schema_version'", [], |_| Ok(()))
            .optional()?
            .is_some();
        if !has_version {
            // Missing db: create it. IMMEDIATE + IF NOT EXISTS makes a race with scrub harmless.
            conn.execute_batch(&format!("BEGIN IMMEDIATE; {DDL_V1} COMMIT;"))?;
        }
        let version: i64 = conn.query_row("SELECT version FROM schema_version LIMIT 1", [], |r| r.get(0)).unwrap_or(0);
        if version > KNOWN_VERSION {
            drop(conn);
            let ro = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
            ro.busy_timeout(std::time::Duration::from_millis(8000))?;
            return Ok(Labels { conn: ro, read_only: true });
        }
        Ok(Labels { conn, read_only: false })
    }

    /// Open the db at `path` strictly read-only (for `trees --mcp`): never
    /// creates or migrates it. None when there's no db yet.
    pub fn open_read_only(path: &Path) -> Result<Option<Self>> {
        if !path.is_file() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(std::time::Duration::from_millis(8000))?;
        Ok(Some(Labels { conn, read_only: true }))
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// How long a statement waits for scrub's write lock before failing with BUSY.
    pub fn set_busy_timeout(&self, ms: u64) -> Result<()> {
        self.conn.busy_timeout(std::time::Duration::from_millis(ms))?;
        Ok(())
    }


    /// Files and folders on disk now carrying tag `id` (folders are tagged by path).
    pub fn files_with_tag(&self, id: i64) -> Vec<PathBuf> {
        let mut v = self.existing_files(&self.hashes_with_tag(id).unwrap_or_default());
        for p in self.paths_with_tag(id).unwrap_or_default() {
            if let Some(r) = kept_path(Path::new(&p)) {
                if !v.contains(&r) {
                    v.push(r);
                }
            }
        }
        v
    }

    /// Every path known to carry the tag called exactly `name`, here or not,
    /// without looking at the disk. None: no such tag.
    pub fn paths_tagged(&self, name: &str) -> Result<Option<Vec<PathBuf>>> {
        let want = name.to_lowercase();
        let Some(id) = self.tags()?.into_iter().find(|t| t.name.to_lowercase() == want).map(|t| t.id) else { return Ok(None) };
        let mut v: Vec<PathBuf> = self.paths_with_tag(id)?.into_iter().map(PathBuf::from).collect();
        for h in self.hashes_with_tag(id)? {
            v.extend(self.paths_for(&h)?.into_iter().map(PathBuf::from));
        }
        Ok(Some(v))
    }

    pub fn files_with_person(&self, id: i64) -> Vec<PathBuf> {
        self.existing_files(&self.hashes_with_person(id).unwrap_or_default())
    }

    pub fn favorite_files(&self) -> Vec<PathBuf> {
        self.existing_files(&self.favorite_hashes().unwrap_or_default())
    }

    /// The tag called `name`: exact (folded) first, else the first that starts with it.
    pub fn find_tag(&self, name: &str) -> Option<Tag> {
        let want = fold(name);
        let tags = self.tags().ok()?;
        tags.iter().find(|t| fold(&t.name) == want).or_else(|| tags.iter().find(|t| fold(&t.name).starts_with(&want))).cloned()
    }

    fn writable(&self) -> Result<()> {
        anyhow::ensure!(!self.read_only, "labels.db is a newer version; trees opened it read-only");
        Ok(())
    }

    fn touch(&self) {
        if let Some(p) = self.conn.path().map(|p| PathBuf::from(format!("{p}.changed"))) {
            let _ = std::fs::write(p, unix_ms().to_string());
        }
    }

    /// The content hash for `path`, from path_cache when size and mtime match,
    /// else computed and cached (unless read-only).
    pub fn hash_for(&self, path: &Path) -> Result<String> {
        let md = std::fs::metadata(path)?;
        let size = md.len() as i64;
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let key = norm_path(path);
        let cached: Option<(String, i64)> = self
            .conn
            .query_row("SELECT h, seen FROM path_cache WHERE path=?1 AND size=?2 AND mtime=?3", params![key, size, mtime], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((h, seen)) = cached {
            // `seen` only feeds scrub's cache pruning, so a day's precision is
            // plenty: a cache hit stays a pure read (no write lock to wait for
            // while scrub is writing) unless the row is more than a day old.
            let now = unix_s();
            if !self.read_only && now - seen > SEEN_EVERY {
                let _ = self.conn.execute("UPDATE path_cache SET seen=?2 WHERE path=?1", params![key, now]);
            }
            return Ok(h);
        }
        // Reading a cloud-only file (OneDrive Files On-Demand) would download
        // it just to look up its labels: a hang on the network and space used
        // on the drive (review H10). Cached hashes above still work.
        if crate::fileops::is_cloud_only(&md) {
            return Err(OnlineOnly(path.to_path_buf()).into());
        }
        let h = hash_file(path)?;
        if !self.read_only {
            self.conn.execute(
                "INSERT INTO path_cache (path,size,mtime,h,seen) VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT(path) DO UPDATE SET size=excluded.size, mtime=excluded.mtime, h=excluded.h, seen=excluded.seen",
                params![key, size, mtime, h, unix_s()],
            )?;
        }
        Ok(h)
    }

    // ---- tags ----

    pub fn tags(&self) -> Result<Vec<Tag>> {
        let mut st = self.conn.prepare("SELECT id, name, color FROM tags ORDER BY name COLLATE NOCASE")?;
        let rows = st.query_map([], |r| Ok(Tag { id: r.get(0)?, name: r.get(1)?, color: r.get(2)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The tag named `name` (case-insensitive), created if missing.
    pub fn ensure_tag(&self, name: &str) -> Result<i64> {
        self.writable()?;
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), "empty tag name");
        self.conn.execute("INSERT INTO tags (name) VALUES (?1) ON CONFLICT(name) DO NOTHING", params![name])?;
        let id = self.conn.query_row("SELECT id FROM tags WHERE name=?1", params![name], |r| r.get(0))?;
        self.touch();
        Ok(id)
    }

    pub fn tags_of(&self, h: &str) -> Result<Vec<Tag>> {
        let mut st = self.conn.prepare(
            "SELECT t.id, t.name, t.color FROM file_tags f JOIN tags t ON t.id=f.tag_id WHERE f.h=?1 ORDER BY t.name COLLATE NOCASE",
        )?;
        let rows = st.query_map(params![h], |r| Ok(Tag { id: r.get(0)?, name: r.get(1)?, color: r.get(2)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_tag(&self, h: &str, tag_id: i64, on: bool) -> Result<()> {
        self.writable()?;
        if on {
            self.conn.execute("INSERT OR IGNORE INTO file_tags (h, tag_id) VALUES (?1, ?2)", params![h, tag_id])?;
        } else {
            self.conn.execute("DELETE FROM file_tags WHERE h=?1 AND tag_id=?2", params![h, tag_id])?;
        }
        self.touch();
        Ok(())
    }

    /// Tags, events and the favourite mark of one content, also on another: a
    /// file that was changed in place keeps them. Faces don't come along:
    /// where they are in the picture may have changed.
    pub fn carry(&self, from: &str, to: &str) -> Result<()> {
        if from == to {
            return Ok(());
        }
        for t in self.tags_of(from)? {
            self.set_tag(to, t.id, true)?;
        }
        if self.is_favorite(from)? {
            self.set_favorite(to, true)?;
        }
        if self.conn.query_row("SELECT 1 FROM file_events WHERE h=?1", params![from], |_| Ok(())).optional()?.is_some() {
            self.writable()?;
            self.conn.execute("INSERT OR IGNORE INTO file_events (h, event_id) SELECT ?2, event_id FROM file_events WHERE h=?1", params![from, to])?;
        }
        Ok(())
    }

    pub fn hashes_with_tag(&self, tag_id: i64) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT h FROM file_tags WHERE tag_id=?1")?;
        let rows = st.query_map(params![tag_id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- folder tags (path_tags) ----

    pub fn path_tags_of(&self, path: &Path) -> Result<Vec<Tag>> {
        let mut st = self.conn.prepare(
            "SELECT t.id, t.name, t.color FROM path_tags p JOIN tags t ON t.id=p.tag_id WHERE p.path=?1 ORDER BY t.name COLLATE NOCASE",
        )?;
        let rows = st.query_map(params![norm_path(path)], |r| Ok(Tag { id: r.get(0)?, name: r.get(1)?, color: r.get(2)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_path_tag(&self, path: &Path, tag_id: i64, on: bool) -> Result<()> {
        self.writable()?;
        let key = norm_path(path);
        if on {
            self.conn.execute("INSERT OR IGNORE INTO path_tags (path, tag_id) VALUES (?1, ?2)", params![key, tag_id])?;
        } else {
            self.conn.execute("DELETE FROM path_tags WHERE path=?1 AND tag_id=?2", params![key, tag_id])?;
        }
        self.touch();
        Ok(())
    }

    // ---- favourites ----

    pub fn is_favorite(&self, h: &str) -> Result<bool> {
        Ok(self.conn.query_row("SELECT 1 FROM favorites WHERE h=?1", params![h], |_| Ok(())).optional()?.is_some())
    }

    pub fn set_favorite(&self, h: &str, on: bool) -> Result<()> {
        self.writable()?;
        if on {
            self.conn.execute("INSERT OR IGNORE INTO favorites (h, added) VALUES (?1, ?2)", params![h, unix_s()])?;
        } else {
            self.conn.execute("DELETE FROM favorites WHERE h=?1", params![h])?;
        }
        self.touch();
        Ok(())
    }

    pub fn favorite_hashes(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT h FROM favorites ORDER BY added DESC")?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn favorite_count(&self) -> Result<usize> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM favorites", [], |r| r.get::<_, i64>(0))? as usize)
    }

    // ---- people (read; naming happens in scrub) ----

    /// People whose name or any alias starts with `query` (folded). Empty query: everyone.
    pub fn find_people(&self, query: &str) -> Result<Vec<Person>> {
        let q = format!("{}%", fold(query).replace('%', "").replace('_', ""));
        let mut st = self.conn.prepare(
            "SELECT DISTINCT p.id, p.name FROM people p JOIN person_aliases a ON a.person_id=p.id
             WHERE a.alias_fold LIKE ?1 ORDER BY p.name COLLATE NOCASE",
        )?;
        let ids: Vec<(i64, String)> = st.query_map(params![q], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        let mut al = self.conn.prepare("SELECT alias FROM person_aliases WHERE person_id=?1 ORDER BY alias COLLATE NOCASE")?;
        ids.into_iter()
            .map(|(id, name)| {
                let aliases = al.query_map(params![id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
                Ok(Person { id, name, aliases })
            })
            .collect()
    }

    // ---- faces (read; scrub writes them) ----

    /// Faces in the file with hash `h`, photo faces first, then by time.
    pub fn faces_of(&self, h: &str) -> Result<Vec<Face>> {
        let mut st = self.conn.prepare(
            "SELECT f.x, f.y, f.w, f.hgt, f.t_ms, p.id, p.name FROM faces f LEFT JOIN people p ON p.id=f.person_id
             WHERE f.h=?1 ORDER BY f.t_ms, f.x",
        )?;
        let rows = st.query_map(params![h], |r| {
            let pid: Option<i64> = r.get(5)?;
            let pname: Option<String> = r.get(6)?;
            Ok(Face { x: r.get(0)?, y: r.get(1)?, w: r.get(2)?, hgt: r.get(3)?, t_ms: r.get(4)?, person: pid.zip(pname) })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Hashes of files a person appears in.
    pub fn hashes_with_person(&self, person_id: i64) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT DISTINCT h FROM faces WHERE person_id=?1")?;
        let rows = st.query_map(params![person_id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Paths trees has seen for a content hash (from path_cache; may be stale, check existence).
    pub fn paths_for(&self, h: &str) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT path FROM path_cache WHERE h=?1 ORDER BY seen DESC")?;
        let rows = st.query_map(params![h], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every tag with how many files and folders carry it.
    pub fn tag_counts(&self) -> Result<Vec<(Tag, usize)>> {
        let mut st = self.conn.prepare(
            "SELECT t.id, t.name, t.color,
                    (SELECT COUNT(*) FROM file_tags f WHERE f.tag_id=t.id) + (SELECT COUNT(*) FROM path_tags p WHERE p.tag_id=t.id)
             FROM tags t ORDER BY t.name COLLATE NOCASE",
        )?;
        let rows = st.query_map([], |r| Ok((Tag { id: r.get(0)?, name: r.get(1)?, color: r.get(2)? }, r.get::<_, i64>(3)? as usize)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Named people with how many files they appear in.
    pub fn people_counts(&self) -> Result<Vec<(i64, String, usize)>> {
        let mut st = self.conn.prepare(
            "SELECT p.id, p.name, COUNT(DISTINCT f.h) FROM people p JOIN faces f ON f.person_id=p.id
             GROUP BY p.id ORDER BY p.name COLLATE NOCASE",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as usize)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Names of the people in the file with hash `h`.
    pub fn people_in(&self, h: &str) -> Result<Vec<String>> {
        let mut st = self.conn.prepare(
            "SELECT DISTINCT p.name FROM faces f JOIN people p ON p.id=f.person_id WHERE f.h=?1 ORDER BY p.name COLLATE NOCASE",
        )?;
        let rows = st.query_map(params![h], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Folders tagged `tag_id` (stored lowercased on Windows).
    pub fn paths_with_tag(&self, tag_id: i64) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT path FROM path_tags WHERE tag_id=?1")?;
        let rows = st.query_map(params![tag_id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Files on disk now for these content hashes: every known path that still
    /// exists, in its real letter case.
    pub fn existing_files(&self, hashes: &[String]) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for h in hashes {
            for p in self.paths_for(h).unwrap_or_default() {
                if let Some(real) = kept_path(Path::new(&p)) {
                    if seen.insert(real.clone()) {
                        out.push(real);
                    }
                }
            }
        }
        out
    }

    pub fn version(&self) -> Result<i64> {
        Ok(self.conn.query_row("SELECT version FROM schema_version LIMIT 1", [], |r| r.get(0))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("trees-labels-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn creates_v1_when_missing() {
        let d = tmp("create");
        let l = Labels::open_at(&d.join("labels.db")).unwrap();
        assert_eq!(l.version().unwrap(), 1);
        assert!(!l.read_only());
        // Opening again doesn't add a second version row.
        drop(l);
        let l = Labels::open_at(&d.join("labels.db")).unwrap();
        let n: i64 = l.conn.query_row("SELECT count(*) FROM schema_version", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn newer_version_opens_read_only() {
        let d = tmp("newer");
        let p = d.join("labels.db");
        {
            let l = Labels::open_at(&p).unwrap();
            l.conn.execute("UPDATE schema_version SET version=2", []).unwrap();
        }
        let l = Labels::open_at(&p).unwrap();
        assert!(l.read_only());
        assert!(l.ensure_tag("x").is_err());
    }

    #[test]
    fn hash_small_and_large_and_format() {
        let d = tmp("hash");
        let small = d.join("s.bin");
        std::fs::write(&small, b"hello").unwrap();
        let h = hash_file(&small).unwrap();
        assert!(h.starts_with("x3s1:") && h.len() == 5 + 32);
        // Small file = xxh3-128 over size LE + whole content.
        let mut want = 5u64.to_le_bytes().to_vec();
        want.extend_from_slice(b"hello");
        assert_eq!(h, format!("x3s1:{:032x}", xxhash_rust::xxh3::xxh3_128(&want)));

        // Large file: a byte outside the sampled chunks doesn't change the hash, one inside does.
        let big = d.join("b.bin");
        let size = 1024 * 1024usize;
        let mut data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        std::fs::write(&big, &data).unwrap();
        let h1 = hash_file(&big).unwrap();
        data[100 * 1024] ^= 1; // between first and middle chunk
        std::fs::write(&big, &data).unwrap();
        assert_eq!(hash_file(&big).unwrap(), h1);
        data[size / 2] ^= 1; // inside the middle chunk
        std::fs::write(&big, &data).unwrap();
        assert_ne!(hash_file(&big).unwrap(), h1);
    }

    #[test]
    fn path_cache_reuses_and_moves_keep_tags() {
        let d = tmp("cache");
        let l = Labels::open_at(&d.join("labels.db")).unwrap();
        let f = d.join("Clip.MP4");
        std::fs::write(&f, b"some video bytes").unwrap();
        let h = l.hash_for(&f).unwrap();
        assert_eq!(l.hash_for(&f).unwrap(), h);
        let tag = l.ensure_tag("Concerts").unwrap();
        assert_eq!(l.ensure_tag("concerts").unwrap(), tag); // NOCASE
        l.set_tag(&h, tag, true).unwrap();
        // Moved file: same content, new path, same labels.
        let moved = d.join("moved.mp4");
        std::fs::rename(&f, &moved).unwrap();
        let h2 = l.hash_for(&moved).unwrap();
        assert_eq!(h2, h);
        assert_eq!(l.tags_of(&h2).unwrap()[0].name, "Concerts");
        assert!(changed_ok(&d));
    }

    fn changed_ok(d: &Path) -> bool {
        d.join("labels.db.changed").exists()
    }

    #[test]
    fn favorites_and_people_lookup() {
        let d = tmp("people");
        let l = Labels::open_at(&d.join("labels.db")).unwrap();
        l.set_favorite("x3s1:00", true).unwrap();
        assert!(l.is_favorite("x3s1:00").unwrap());
        l.set_favorite("x3s1:00", false).unwrap();
        assert!(!l.is_favorite("x3s1:00").unwrap());

        // scrub writes people; simulate it.
        l.conn.execute("INSERT INTO people (id,name,created,updated) VALUES (1,'Gabe',0,0)", []).unwrap();
        for a in ["Gabe", "Gabriel", "Me"] {
            l.conn.execute("INSERT INTO person_aliases VALUES (1,?1,?2)", params![a, fold(a)]).unwrap();
        }
        l.conn.execute("INSERT INTO people (id,name,created,updated) VALUES (2,'Zoë',0,0)", []).unwrap();
        l.conn.execute("INSERT INTO person_aliases VALUES (2,'Zoë',?1)", params![fold("Zoë")]).unwrap();

        let p = l.find_people("gabr").unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].name, "Gabe");
        assert_eq!(p[0].aliases.len(), 3);
        assert_eq!(l.find_people("me").unwrap()[0].id, 1);
        assert_eq!(l.find_people("zoe").unwrap()[0].id, 2);
        assert_eq!(l.find_people("").unwrap().len(), 2);
    }

    #[test]
    fn faces_unique_for_photos_and_found_by_person() {
        let d = tmp("faces");
        let l = Labels::open_at(&d.join("labels.db")).unwrap();
        l.conn.execute("INSERT INTO people (id,name,created,updated) VALUES (1,'Gabe',0,0)", []).unwrap();
        let ins = "INSERT INTO faces (h,x,y,w,hgt,person_id,source,updated) VALUES ('x3s1:aa',100,200,300,400,1,'user',0)
                   ON CONFLICT(h,t_ms,x,y,w,hgt) DO UPDATE SET person_id=excluded.person_id";
        l.conn.execute(ins, []).unwrap();
        l.conn.execute(ins, []).unwrap(); // same photo box again: upsert, not a duplicate
        let f = l.faces_of("x3s1:aa").unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].t_ms, -1);
        assert_eq!(f[0].person, Some((1, "Gabe".into())));
        assert_eq!(l.hashes_with_person(1).unwrap(), vec!["x3s1:aa".to_string()]);
    }

    /// A labelled file that was replaced by a link to another computer, or is in
    /// a folder that was, isn't looked for there.
    #[cfg(windows)]
    #[test]
    fn labels_dont_follow_links_to_other_computers() {
        let d = tmp("keptlinks");
        let l = Labels::open_at(&d.join("labels.db")).unwrap();
        let t = l.ensure_tag("trip").unwrap();
        for n in ["a", "b", "c"] {
            std::fs::create_dir(d.join(n)).unwrap();
            std::fs::write(d.join(n).join("f.txt"), n).unwrap();
            let h = l.hash_for(&d.join(n).join("f.txt")).unwrap();
            l.set_tag(&h, t, true).unwrap();
            l.set_favorite(&h, true).unwrap();
        }
        l.set_path_tag(&d.join("b"), t, true).unwrap();
        assert_eq!((l.files_with_tag(t).len(), l.favorite_files().len()), (4, 3));
        std::fs::rename(d.join("a/f.txt"), d.join("old.txt")).unwrap();
        if !crate::links::tests::unsure(&d.join("a/f.txt"), &d.join("old.txt")) {
            return;
        }
        std::fs::rename(d.join("b"), d.join("old")).unwrap();
        std::os::windows::fs::symlink_dir(format!(r"\\?\GLOBALROOT\??\{}", d.join("old").display()), d.join("b")).unwrap();
        assert!(d.join("b/f.txt").is_file());
        let c = real_path(&d.join("c/f.txt")).unwrap();
        assert_eq!(l.files_with_tag(t), [c.clone()]);
        assert_eq!(l.favorite_files(), [c]);
        // One that stays here is found as before.
        std::fs::remove_dir(d.join("b")).unwrap();
        std::os::windows::fs::symlink_dir(d.join("old"), d.join("b")).unwrap();
        assert_eq!(l.favorite_files().len(), 2);
        drop(l);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn paths_tagged_takes_the_exact_name_only() {
        let d = tmp("exact");
        let l = Labels::open_at(&d.join("labels.db")).unwrap();
        let id = l.ensure_tag("Trip photos").unwrap();
        l.set_path_tag(&d, id, true).unwrap();
        assert!(l.paths_tagged("Trip").unwrap().is_none());
        assert_eq!(l.paths_tagged("trip PHOTOS").unwrap().map(|v| v.len()), Some(1));
    }

    #[test]
    fn folder_tags_case_insensitive_on_windows() {
        let d = tmp("ptags");
        let l = Labels::open_at(&d.join("labels.db")).unwrap();
        let t = l.ensure_tag("Work").unwrap();
        l.set_path_tag(&d.join("Projects"), t, true).unwrap();
        let other_case = if cfg!(windows) { d.join("PROJECTS") } else { d.join("Projects") };
        assert_eq!(l.path_tags_of(&other_case).unwrap().len(), 1);
        l.set_path_tag(&d.join("Projects"), t, false).unwrap();
        assert!(l.path_tags_of(&d.join("Projects")).unwrap().is_empty());
    }

    #[test]
    fn fold_strips_case_and_diacritics() {
        assert_eq!(fold("  Zoë Ångström "), "zoe angstrom");
    }

    #[test]
    fn counts_favourites_and_files_on_disk() {
        let d = tmp("counts");
        let l = Labels::open_at(&d.join("labels.db")).unwrap();
        let a = d.join("Holiday Clip.mp4");
        let b = d.join("b.mp4");
        std::fs::write(&a, b"aaaa").unwrap();
        std::fs::write(&b, b"bbbb").unwrap();
        let (ha, hb) = (l.hash_for(&a).unwrap(), l.hash_for(&b).unwrap());
        let beach = l.ensure_tag("Beach").unwrap();
        let empty = l.ensure_tag("Empty").unwrap();
        l.set_tag(&ha, beach, true).unwrap();
        l.set_tag(&hb, beach, true).unwrap();
        l.set_path_tag(&d, beach, true).unwrap();
        let counts = l.tag_counts().unwrap();
        assert_eq!(counts.iter().find(|(t, _)| t.id == beach).unwrap().1, 3);
        assert_eq!(counts.iter().find(|(t, _)| t.id == empty).unwrap().1, 0);

        l.set_favorite(&ha, true).unwrap();
        assert_eq!(l.favorite_count().unwrap(), 1);
        // Files come back in their real letter case, and gone files drop out.
        let files = l.existing_files(&l.favorite_hashes().unwrap());
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name().unwrap(), "Holiday Clip.mp4");
        std::fs::remove_file(&b).unwrap();
        assert!(l.existing_files(&[hb]).is_empty());
        assert_eq!(l.paths_with_tag(beach).unwrap().len(), 1);
        assert!(l.people_counts().unwrap().is_empty());
    }


    /// Fills a store for a look at the UI by hand:
    /// `TREES_SEED_DB=F:\x\labels.db TREES_SEED_FILES=F:\some\folder cargo test seed_demo_store -- --ignored`
    #[test]
    #[ignore]
    fn seed_demo_store() {
        let db = PathBuf::from(std::env::var("TREES_SEED_DB").unwrap());
        let dir = PathBuf::from(std::env::var("TREES_SEED_FILES").unwrap());
        let l = Labels::open_at(&db).unwrap();
        let tags: Vec<i64> = ["Beach", "Kyiv", "Work"].iter().map(|t| l.ensure_tag(t).unwrap()).collect();
        let files: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.is_file()).take(6).collect();
        for (i, f) in files.iter().enumerate() {
            let h = l.hash_for(f).unwrap();
            l.set_tag(&h, tags[i % 3], true).unwrap();
            if i == 0 {
                l.set_tag(&h, tags[1], true).unwrap();
                l.set_favorite(&h, true).unwrap();
            }
        }
        l.set_path_tag(&dir, tags[2], true).unwrap();
    }

}
