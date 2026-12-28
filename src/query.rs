//! The search box's little language: plain words, "quoted phrases", -words
//! to leave out, and filter tokens:
//!
//! `type:video|image|audio|doc|code|archive|app|folder`, `ext:mp4`,
//! `size:>1gb` / `size:<10mb` / `size:1mb..5mb`, `modified:<7d` (or
//! `changed:`; m = minutes, h, d, w, mo = months, y) / `modified:2026` / `modified:2026-03` / `modified:today`,
//! `tag:<name>`, `person:<name>`, `fav`, `in:<folder name>`.
//!
//! Parsing is pure (the clock is passed in) so it's easy to test; tags,
//! people and favourites are only named here and resolved to files by the
//! app, which owns the label store.

use std::path::Path;

use crate::entries::{self, Kind};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    /// Lower-cased words the name must contain (`*` and `?` are wildcards).
    pub words: Vec<String>,
    /// Lower-cased phrases the name must contain as written.
    pub phrases: Vec<String>,
    /// Lower-cased words or phrases the name must not contain.
    pub exclude: Vec<String>,
    pub kinds: Vec<Kind>,
    /// Extensions without the dot, lower-cased.
    pub exts: Vec<String>,
    /// Inclusive bounds in bytes.
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Modified at or after / before (unix seconds).
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub tags: Vec<String>,
    pub people: Vec<String>,
    pub fav: bool,
    /// Lower-cased folder names: some folder on the way down must contain one.
    pub within: Vec<String>,
    /// Negated filters (`-type:video`, `-ext:mkv`, `-in:node_modules`,
    /// `-size:>1gb`, `-modified:<7d`): items matching any of them are left out.
    pub not_kinds: Vec<Kind>,
    pub not_exts: Vec<String>,
    pub not_within: Vec<String>,
    /// Inclusive byte ranges to leave out.
    pub not_sizes: Vec<(Option<u64>, Option<u64>)>,
    /// [after, before) date ranges to leave out.
    pub not_dates: Vec<(Option<i64>, Option<i64>)>,
    /// `-tag:`, `-person:`, `-fav`: files carrying these are left out (the
    /// app resolves them in the label store, like the positive ones).
    pub not_tags: Vec<String>,
    pub not_people: Vec<String>,
    pub not_fav: bool,
    /// Tokens that didn't make sense ("size:huge"), for a hint.
    pub problems: Vec<String>,
}

/// What a query is tested against.
pub struct Facts<'a> {
    pub name: &'a str,
    /// The folder holding it, relative to where the search started.
    pub rel_dir: &'a Path,
    pub size: u64,
    /// Unix seconds.
    pub modified: Option<i64>,
    pub is_dir: bool,
    /// The kind, when the caller knows better than the extension (a `.ts`
    /// that's TypeScript, not video). None: from the extension.
    pub kind: Option<Kind>,
}

const KEYS: &[(&str, &str)] = &[
    ("type:", "video, image, audio, doc, code, archive, app, folder"),
    ("ext:", "a file extension, like mp4"),
    ("size:", "bigger or smaller than, like >1gb or <10mb"),
    ("modified:", "when it changed, like <30m, <7d, <6mo or 2026"),
    ("tag:", "files with a tag"),
    ("person:", "photos of someone"),
    ("fav", "favourites only"),
    ("in:", "inside a folder with this name"),
    ("-", "leave out names with a word, like -sample"),
    ("\"", "an exact phrase, like \"season 2\""),
];

const KIND_WORDS: &[(&str, Kind)] = &[
    ("video", Kind::Video),
    ("videos", Kind::Video),
    ("movie", Kind::Video),
    ("movies", Kind::Video),
    ("image", Kind::Image),
    ("images", Kind::Image),
    ("photo", Kind::Image),
    ("photos", Kind::Image),
    ("picture", Kind::Image),
    ("pic", Kind::Image),
    ("audio", Kind::Audio),
    ("music", Kind::Audio),
    ("sound", Kind::Audio),
    ("doc", Kind::Document),
    ("docs", Kind::Document),
    ("document", Kind::Document),
    ("documents", Kind::Document),
    ("text", Kind::Document),
    ("code", Kind::Code),
    ("source", Kind::Code),
    ("archive", Kind::Archive),
    ("archives", Kind::Archive),
    ("zip", Kind::Archive),
    ("app", Kind::App),
    ("apps", Kind::App),
    ("program", Kind::App),
    ("folder", Kind::Folder),
    ("folders", Kind::Folder),
    ("dir", Kind::Folder),
    ("other", Kind::Other),
];

/// The value list shown after `type:`.
const KIND_HINTS: &[&str] = &["video", "image", "audio", "doc", "code", "archive", "app", "folder"];
const EXT_HINTS: &[&str] = &["mp4", "mkv", "jpg", "png", "pdf", "docx", "zip", "mp3", "exe", "rs", "txt", "psd"];
const SIZE_HINTS: &[(&str, &str)] = &[(">1gb", "bigger than 1 GB"), (">100mb", "bigger than 100 MB"), ("<10mb", "smaller than 10 MB"), ("<1mb", "smaller than 1 MB"), ("100mb..1gb", "between")];

#[derive(Debug, PartialEq)]
struct Token {
    neg: bool,
    key: Option<String>,
    value: String,
    quoted: bool,
}

fn is_key(k: &str) -> bool {
    matches!(k, "type" | "kind" | "is" | "ext" | "size" | "modified" | "changed" | "date" | "tag" | "person" | "in")
}

/// Split the box's text into tokens: quotes keep spaces, `-` negates,
/// `key:value` (and `key:"a value"`) are filters.
fn tokens(s: &str) -> Vec<Token> {
    let cs: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < cs.len() {
        if cs[i].is_whitespace() {
            i += 1;
            continue;
        }
        let mut neg = false;
        if cs[i] == '-' && i + 1 < cs.len() && !cs[i + 1].is_whitespace() {
            neg = true;
            i += 1;
        }
        if cs[i] == '"' {
            let start = i + 1;
            let mut j = start;
            while j < cs.len() && cs[j] != '"' {
                j += 1;
            }
            out.push(Token { neg, key: None, value: cs[start..j].iter().collect(), quoted: true });
            i = j + 1;
            continue;
        }
        let start = i;
        while i < cs.len() && !cs[i].is_whitespace() && cs[i] != ':' {
            i += 1;
        }
        let head: String = cs[start..i].iter().collect();
        if i < cs.len() && cs[i] == ':' && is_key(&head.to_lowercase()) {
            i += 1;
            let (value, quoted) = if i < cs.len() && cs[i] == '"' {
                let vs = i + 1;
                let mut j = vs;
                while j < cs.len() && cs[j] != '"' {
                    j += 1;
                }
                let v: String = cs[vs..j].iter().collect();
                i = j + 1;
                (v, true)
            } else {
                let vs = i;
                while i < cs.len() && !cs[i].is_whitespace() {
                    i += 1;
                }
                (cs[vs..i].iter().collect(), false)
            };
            out.push(Token { neg, key: Some(head.to_lowercase()), value, quoted });
        } else {
            // A plain word (which may hold a colon, like "12:30").
            while i < cs.len() && !cs[i].is_whitespace() {
                i += 1;
            }
            out.push(Token { neg, key: None, value: cs[start..i].iter().collect(), quoted: false });
        }
    }
    out
}

/// "1gb", "1.5 MB", "300k", "42" (bytes).
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim().to_lowercase();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let mul: f64 = match unit.trim() {
        "" | "b" | "bytes" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024f64.powi(4),
        _ => return None,
    };
    (n >= 0.0).then(|| (n * mul).round() as u64)
}

/// "5m" or "30min" (minutes), "3h", "7d", "2w", "6mo" (months), "1y": seconds.
pub fn parse_age(s: &str) -> Option<i64> {
    let s = s.trim().to_lowercase();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let mul = match unit.trim() {
        "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
        "" | "d" | "day" | "days" => 86_400.0,
        "w" | "wk" | "week" | "weeks" => 7.0 * 86_400.0,
        "mo" | "mon" | "month" | "months" => 30.0 * 86_400.0,
        "y" | "yr" | "year" | "years" => 365.0 * 86_400.0,
        _ => return None,
    };
    Some((n * mul) as i64)
}

/// Local midnight at the start of a day (unix seconds).
fn local_day(y: i32, m: u32, d: u32) -> Option<i64> {
    use chrono::TimeZone;
    chrono::Local.with_ymd_and_hms(y, m, d, 0, 0, 0).earliest().map(|t| t.timestamp())
}

/// A calendar span: "2026", "2026-03", "2026-03-05", "today", "yesterday".
/// [start, end) in unix seconds.
pub fn parse_span(s: &str, now: i64) -> Option<(i64, i64)> {
    use chrono::{Datelike, Duration, NaiveDate};
    let s = s.trim().to_lowercase();
    let today = chrono::DateTime::from_timestamp(now, 0)?.with_timezone(&chrono::Local).date_naive();
    let day = |d: NaiveDate| local_day(d.year(), d.month(), d.day());
    match s.as_str() {
        "today" => return Some((day(today)?, day(today + Duration::days(1))?)),
        "yesterday" => return Some((day(today - Duration::days(1))?, day(today)?)),
        _ => {}
    }
    let parts: Vec<&str> = s.split(['-', '/', '.']).collect();
    let y: i32 = parts.first()?.parse().ok().filter(|y| (1970..=2200).contains(y))?;
    match parts.len() {
        1 => Some((local_day(y, 1, 1)?, local_day(y + 1, 1, 1)?)),
        2 => {
            let m: u32 = parts[1].parse().ok().filter(|m| (1..=12).contains(m))?;
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            Some((local_day(y, m, 1)?, local_day(ny, nm, 1)?))
        }
        3 => {
            let m: u32 = parts[1].parse().ok()?;
            let d: u32 = parts[2].parse().ok()?;
            let date = NaiveDate::from_ymd_opt(y, m, d)?;
            Some((day(date)?, day(date + Duration::days(1))?))
        }
        _ => None,
    }
}

/// Split a leading comparison off: (">", "1gb").
fn comparison(v: &str) -> (&str, &str) {
    for op in [">=", "<=", ">", "<", "="] {
        if let Some(rest) = v.strip_prefix(op) {
            return (op, rest);
        }
    }
    ("", v)
}

impl Query {
    pub fn parse(text: &str, now: i64) -> Query {
        let mut q = Query::default();
        for t in tokens(text) {
            let v = t.value.trim();
            let Some(key) = &t.key else {
                if v.is_empty() {
                    continue;
                }
                let low = v.to_lowercase();
                let fav_word = matches!(low.as_str(), "fav" | "favs" | "favorite" | "favourite" | "favorites" | "favourites");
                if t.neg && fav_word && !t.quoted {
                    // "fav" means favourites, so "-fav" leaves them out.
                    q.not_fav = true;
                } else if t.neg {
                    q.exclude.push(low);
                } else if t.quoted {
                    q.phrases.push(low);
                } else if fav_word {
                    q.fav = true;
                } else {
                    q.words.push(low);
                }
                continue;
            };
            if v.is_empty() {
                // "type:" while still typing: nothing yet.
                continue;
            }
            let low = v.to_lowercase();
            let ok = if t.neg {
                // Review C2: "-ext:mkv" used to mean "only mkv". Parse the
                // filter on its own, then turn it into a leave-out rule.
                let mut sub = Query::default();
                apply_key(&mut sub, key, v, low, now) && q.leave_out(sub)
            } else {
                apply_key(&mut q, key, v, low, now)
            };
            if !ok {
                q.problems.push(format!("{}{key}:{v}", if t.neg { "-" } else { "" }));
            }
        }
        q
    }

    /// Move a parsed filter's conditions into the leave-out lists.
    fn leave_out(&mut self, sub: Query) -> bool {
        self.not_tags.extend(sub.tags);
        self.not_people.extend(sub.people);
        self.not_fav |= sub.fav;
        self.not_kinds.extend(sub.kinds);
        self.not_exts.extend(sub.exts);
        self.not_within.extend(sub.within);
        if sub.min_size.is_some() || sub.max_size.is_some() {
            self.not_sizes.push((sub.min_size, sub.max_size));
        }
        if sub.after.is_some() || sub.before.is_some() {
            self.not_dates.push((sub.after, sub.before));
        }
        true
    }
}

/// Apply one `key:value` filter to `q`; false when the value makes no sense.
fn apply_key(q: &mut Query, key: &str, v: &str, low: String, now: i64) -> bool {
            match key {
                "type" | "kind" | "is" => {
                    if key == "is" && matches!(low.as_str(), "fav" | "favs" | "favorite" | "favourite") {
                        q.fav = true;
                        true
                    } else {
                        let mut any = false;
                        for part in low.split([',', '|']) {
                            if let Some((_, k)) = KIND_WORDS.iter().find(|(w, _)| *w == part) {
                                if !q.kinds.contains(k) {
                                    q.kinds.push(*k);
                                }
                                any = true;
                            }
                        }
                        any
                    }
                }
                "ext" => {
                    for part in low.split([',', '|']) {
                        let e = part.trim_start_matches("*.").trim_start_matches('.');
                        if !e.is_empty() {
                            q.exts.push(e.to_string());
                        }
                    }
                    true
                }
                "size" => {
                    if let Some((a, b)) = low.split_once("..") {
                        match (parse_size(a), parse_size(b)) {
                            (Some(a), Some(b)) => {
                                q.min_size = Some(a.min(b));
                                q.max_size = Some(a.max(b));
                                true
                            }
                            _ => false,
                        }
                    } else {
                        let (op, rest) = comparison(&low);
                        match parse_size(rest) {
                            // Nothing is smaller than 0 bytes (review C3: it matched empty files).
                            Some(0) if op == "<" => false,
                            Some(n) => {
                                match op {
                                    ">" => q.min_size = Some(n.saturating_add(1)),
                                    "<" => q.max_size = Some(n.saturating_sub(1)),
                                    "<=" => q.max_size = Some(n),
                                    "=" => {
                                        q.min_size = Some(n);
                                        q.max_size = Some(n);
                                    }
                                    _ => q.min_size = Some(n),
                                }
                                true
                            }
                            None => false,
                        }
                    }
                }
                "modified" | "changed" | "date" => {
                    let (op, rest) = comparison(&low);
                    if let Some(span) = parse_span(rest, now) {
                        // Hunt A A5: ">=" and "<=" take the named month or year in.
                        match op {
                            "<" => q.before = Some(span.0),
                            "<=" => q.before = Some(span.1),
                            ">" => q.after = Some(span.1),
                            ">=" => q.after = Some(span.0),
                            _ => {
                                q.after = Some(span.0);
                                q.before = Some(span.1);
                            }
                        }
                        true
                    } else if let Some(age) = parse_age(rest) {
                        // "<7d": changed within the last 7 days; ">1y": longer ago.
                        match op {
                            ">" | ">=" => q.before = Some(now - age),
                            _ => q.after = Some(now - age),
                        }
                        true
                    } else {
                        false
                    }
                }
                "tag" => {
                    q.tags.push(v.to_string());
                    true
                }
                "person" => {
                    q.people.push(v.to_string());
                    true
                }
                "in" => {
                    q.within.push(low);
                    true
                }
                _ => false,
            }
}

impl Query {

    /// Nothing to search for (a lone -word would list everything).
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
            && self.phrases.is_empty()
            && self.kinds.is_empty()
            && self.exts.is_empty()
            && self.min_size.is_none()
            && self.max_size.is_none()
            && self.after.is_none()
            && self.before.is_none()
            && self.tags.is_empty()
            && self.people.is_empty()
            && !self.fav
            && self.within.is_empty()
    }

    /// Tags, people or favourites: the app has to look those up.
    pub fn needs_labels(&self) -> bool {
        !self.tags.is_empty() || !self.people.is_empty() || self.fav || !self.not_tags.is_empty() || !self.not_people.is_empty() || self.not_fav
    }

    /// Only plain words (the old kind of search).
    pub fn words_only(&self) -> bool {
        let mut plain = Query { words: self.words.clone(), ..Query::default() };
        plain.problems = self.problems.clone();
        *self == plain
    }

    /// Folders can't match a size or a file type.
    fn folders_excluded(&self) -> bool {
        !self.exts.is_empty() || self.min_size.is_some() || self.max_size.is_some() || (!self.kinds.is_empty() && !self.kinds.contains(&Kind::Folder))
    }

    /// Test one item (everything but tags, people and favourites, which
    /// the caller checks against the files it looked up).
    pub fn matches(&self, f: &Facts) -> bool {
        self.matches_name_kind(f.name, f.is_dir, f.kind) && self.matches_meta(f) && self.matches_within(f.rel_dir)
    }

    /// `type:` filters are in use, so the caller should work out the real
    /// kind (`entries::kind_at`) for `Facts::kind`.
    pub fn uses_kinds(&self) -> bool {
        !self.kinds.is_empty() || !self.not_kinds.is_empty()
    }

    /// Like `matches`, without `in:` (for a plain folder listing).
    pub fn matches_here(&self, f: &Facts) -> bool {
        self.matches_name_kind(f.name, f.is_dir, f.kind) && self.matches_meta(f)
    }

    pub fn matches_name(&self, name: &str, is_dir: bool) -> bool {
        self.matches_name_kind(name, is_dir, None)
    }

    fn matches_name_kind(&self, name: &str, is_dir: bool, known: Option<Kind>) -> bool {
        if is_dir && self.folders_excluded() {
            return false;
        }
        if self.words.is_empty() && self.phrases.is_empty() && self.exclude.is_empty() && self.kinds.is_empty() && self.exts.is_empty() && self.not_kinds.is_empty() && self.not_exts.is_empty() {
            return true;
        }
        let lower;
        let n = if name.bytes().any(|b| b.is_ascii_uppercase() || b >= 0x80) {
            lower = name.to_lowercase();
            lower.as_str()
        } else {
            name
        };
        let has = |w: &str| if w.contains('*') || w.contains('?') { entries::wildcard(n, w) } else { n.contains(w) };
        if !self.words.iter().all(|w| has(w)) || !self.phrases.iter().all(|p| n.contains(p.as_str())) || self.exclude.iter().any(|w| has(w)) {
            return false;
        }
        if !self.kinds.is_empty() || !self.exts.is_empty() || !self.not_kinds.is_empty() || !self.not_exts.is_empty() {
            let ext = if is_dir { String::new() } else { entries::ext_of(name) };
            let kind = known.unwrap_or_else(|| entries::kind_of(&ext, is_dir));
            if !self.kinds.is_empty() && !self.kinds.contains(&kind) {
                return false;
            }
            // "tar.gz": a two-part extension matches the name's end (review C3).
            let ext_is = |e: &String| *e == ext || (!is_dir && e.contains('.') && n.strip_suffix(e.as_str()).is_some_and(|rest| rest.ends_with('.') && rest.len() > 1));
            if !self.exts.is_empty() && !self.exts.iter().any(ext_is) {
                return false;
            }
            if self.not_kinds.contains(&kind) || (!is_dir && self.not_exts.iter().any(ext_is)) {
                return false;
            }
        }
        true
    }

    fn matches_meta(&self, f: &Facts) -> bool {
        if self.min_size.is_some_and(|m| f.size < m) || self.max_size.is_some_and(|m| f.size > m) {
            return false;
        }
        if self.after.is_some() || self.before.is_some() {
            let Some(t) = f.modified else { return false };
            if self.after.is_some_and(|a| t < a) || self.before.is_some_and(|b| t >= b) {
                return false;
            }
        }
        // Folders have no size of their own here, so size ranges leave out files only.
        if !f.is_dir && self.not_sizes.iter().any(|(lo, hi)| lo.is_none_or(|m| f.size >= m) && hi.is_none_or(|m| f.size <= m)) {
            return false;
        }
        if let Some(t) = f.modified {
            if self.not_dates.iter().any(|(a, b)| a.is_none_or(|a| t >= a) && b.is_none_or(|b| t < b)) {
                return false;
            }
        }
        true
    }

    fn matches_within(&self, rel_dir: &Path) -> bool {
        let has = |w: &String| rel_dir.components().any(|c| c.as_os_str().to_string_lossy().to_lowercase().contains(w.as_str()));
        self.within.iter().all(has) && !self.not_within.iter().any(has)
    }
}

/// One autocomplete suggestion: what it shows and the box's text after it.
#[derive(Clone, Debug, PartialEq)]
pub struct Hint {
    pub label: String,
    pub detail: String,
    pub text: String,
}

fn quote(v: &str) -> String {
    if v.contains(' ') { format!("\"{v}\"") } else { v.to_string() }
}

/// Suggestions for the token being typed at the end of `text`. With an
/// empty box: the filters there are. `tags`, `people` and `folders` fill in
/// values for `tag:`, `person:` and `in:`.
pub fn hints(text: &str, tags: &[String], people: &[String], folders: &[String], now: i64) -> Vec<Hint> {
    // Inside an open quote: nothing to suggest.
    if text.chars().filter(|c| *c == '"').count() % 2 == 1 {
        return Vec::new();
    }
    // Step over the whole space char: a no-break or ideographic space is more than one byte.
    let cut = text.char_indices().rev().find(|(_, c)| c.is_whitespace()).map(|(i, c)| i + c.len_utf8()).unwrap_or(0);
    let (before, last) = text.split_at(cut);
    let (neg, last) = match last.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", last),
    };
    let mut out = Vec::new();
    let low = last.to_lowercase();
    match low.split_once(':') {
        None => {
            if low.is_empty() && !text.trim().is_empty() {
                return out;
            }
            for (k, d) in KEYS {
                if neg == "-" && (*k == "-" || *k == "\"") {
                    continue;
                }
                if low.is_empty() || (k.starts_with(&low) && *k != low) {
                    // "-" and "\"" are just shown as a reminder.
                    let text = if matches!(*k, "-" | "\"") { text.to_string() } else { format!("{before}{neg}{k}") };
                    out.push(Hint { label: k.to_string(), detail: d.to_string(), text });
                }
            }
        }
        Some((key, part)) => {
            if !is_key(key) {
                return out;
            }
            let part = part.trim_matches('"');
            let mut push = |v: &str, detail: String| {
                if v.to_lowercase().starts_with(part) && v.to_lowercase() != part {
                    out.push(Hint { label: format!("{key}:{v}"), detail, text: format!("{before}{neg}{key}:{} ", quote(v)) });
                }
            };
            match key {
                "type" | "kind" => KIND_HINTS.iter().for_each(|k| push(k, String::new())),
                "ext" => EXT_HINTS.iter().for_each(|e| push(e, String::new())),
                "size" => SIZE_HINTS.iter().for_each(|(v, d)| push(v, d.to_string())),
                "modified" | "changed" | "date" => {
                    use chrono::Datelike;
                    let year = chrono::DateTime::from_timestamp(now, 0).map(|t| t.with_timezone(&chrono::Local).year()).unwrap_or(2026);
                    push("today", "changed today".into());
                    push("<30m", "in the last 30 minutes".into());
                    push("<7d", "in the last week".into());
                    push("<30d", "in the last month".into());
                    push(">1y", "more than a year ago".into());
                    push(&year.to_string(), "this year".into());
                    push(&(year - 1).to_string(), "last year".into());
                }
                "tag" => tags.iter().for_each(|t| push(t, "tag".into())),
                "person" => people.iter().for_each(|p| push(p, "person".into())),
                "in" => folders.iter().for_each(|f| push(f, "folder".into())),
                _ => {}
            }
        }
    }
    out.truncate(8);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const NOW: i64 = 1_780_000_000; // mid 2026

    fn f<'a>(name: &'a str, dir: &'a Path, size: u64, modified: i64) -> Facts<'a> {
        Facts { name, rel_dir: dir, size, modified: Some(modified), is_dir: false, kind: None }
    }

    #[test]
    fn tokens_split_quotes_negation_and_keys() {
        let t = tokens(r#"holiday -sample "season 2" type:video in:"My Shows" 12:30"#);
        assert_eq!(t.len(), 6);
        assert_eq!(t[0], Token { neg: false, key: None, value: "holiday".into(), quoted: false });
        assert_eq!(t[1], Token { neg: true, key: None, value: "sample".into(), quoted: false });
        assert_eq!(t[2], Token { neg: false, key: None, value: "season 2".into(), quoted: true });
        assert_eq!(t[3].key.as_deref(), Some("type"));
        assert_eq!(t[4], Token { neg: false, key: Some("in".into()), value: "My Shows".into(), quoted: true });
        // Not a known key: a plain word.
        assert_eq!(t[5], Token { neg: false, key: None, value: "12:30".into(), quoted: false });
        // A lone dash is a word, an unclosed quote runs to the end.
        assert_eq!(tokens("- x")[0].value, "-");
        assert_eq!(tokens("\"open end")[0].value, "open end");
    }

    #[test]
    fn negated_filters_leave_out() {
        // Review C2 / hunt A A4: every keyed token, negated, must exclude.
        let root = Path::new("");
        let nm = PathBuf::from("app/node_modules/x");
        let src = PathBuf::from("app/src");
        let gb = 1u64 << 30;
        let q = Query::parse("size:>1gb -ext:mkv", NOW);
        assert!(q.problems.is_empty());
        assert!(!q.matches(&f("big.mkv", root, 2 * gb, NOW)), "-ext:mkv leaves mkv out");
        assert!(q.matches(&f("big.mp4", root, 2 * gb, NOW)));
        assert!(!q.matches(&f("small.mp4", root, 10, NOW)), "the positive size filter still holds");
        let q = Query::parse("*.js -in:node_modules", NOW);
        assert!(!q.matches(&f("a.js", &nm, 1, NOW)));
        assert!(q.matches(&f("a.js", &src, 1, NOW)));
        let q = Query::parse("clip -type:video", NOW);
        assert!(!q.matches(&f("clip.mp4", root, 1, NOW)));
        assert!(q.matches(&f("clip.txt", root, 1, NOW)));
        let q = Query::parse("clip -type:folder", NOW);
        assert!(!q.matches(&Facts { name: "clip", rel_dir: root, size: 0, modified: Some(NOW), is_dir: true, kind: None }));
        assert!(q.matches(&f("clip.txt", root, 1, NOW)));
        let q = Query::parse("clip -size:>1gb", NOW);
        assert!(!q.matches(&f("clip.mp4", root, 2 * gb, NOW)));
        assert!(q.matches(&f("clip.mp4", root, gb, NOW)));
        let q = Query::parse("clip -size:1mb..5mb", NOW);
        assert!(!q.matches(&f("clip", root, 2 << 20, NOW)));
        assert!(q.matches(&f("clip", root, 6 << 20, NOW)));
        let q = Query::parse("clip -modified:<7d", NOW);
        assert!(!q.matches(&f("clip", root, 1, NOW - 86_400)), "changed yesterday: left out");
        assert!(q.matches(&f("clip", root, 1, NOW - 30 * 86_400)));
        let q = Query::parse("clip -modified:2026", NOW);
        assert!(!q.matches(&f("clip", root, 1, NOW)));
        assert!(q.matches(&f("clip", root, 1, NOW - 2 * 365 * 86_400)));
        let q = Query::parse("clip -ext:mp4,mkv -kind:image", NOW);
        assert!(!q.matches(&f("clip.mkv", root, 1, NOW)) && !q.matches(&f("clip.jpg", root, 1, NOW)));
        assert!(q.matches(&f("clip.txt", root, 1, NOW)));
        // Not positive any more.
        let q = Query::parse("clip -ext:mkv", NOW);
        assert!(q.exts.is_empty() && q.kinds.is_empty() && q.within.is_empty());
        // Labels left out: never searched for, and understood.
        for t in ["-tag:x", "-person:ann", "-is:fav", "-fav"] {
            let q = Query::parse(&format!("clip {t}"), NOW);
            assert!(q.tags.is_empty() && q.people.is_empty() && !q.fav, "{t}");
            assert!(q.problems.is_empty(), "{t}: {:?}", q.problems);
            assert!(q.needs_labels(), "{t}");
            assert!(q.exclude.is_empty(), "{t} is not a name word");
        }
        let q = Query::parse("clip -tag:\"Summer trip\" -person:Ann -is:fav", NOW);
        assert_eq!(q.not_tags, ["Summer trip"]);
        assert_eq!(q.not_people, ["Ann"]);
        assert!(q.not_fav);
        // A quoted "fav" is still a name word.
        assert_eq!(Query::parse("clip -\"fav\"", NOW).exclude, ["fav"]);
        // A bad negated value is a problem too.
        assert_eq!(Query::parse("-size:huge", NOW).problems, ["-size:huge"]);
    }

    #[test]
    fn hints_after_a_wide_space() {
        // A no-break or ideographic space is more than one byte: no panic.
        for s in ["a\u{a0}ty", "a\u{3000}ty", "日本\u{3000}ext:"] {
            let _ = hints(s, &[], &[], &[], NOW);
        }
    }

    #[test]
    fn parse_fills_every_filter() {
        let q = Query::parse(r#"Beach -raw "day one" type:image,video ext:.JPG size:>1gb modified:<7d tag:"Summer trip" person:Ann fav in:dcim"#, NOW);
        assert_eq!(q.words, ["beach"]);
        assert_eq!(q.exclude, ["raw"]);
        assert_eq!(q.phrases, ["day one"]);
        assert_eq!(q.kinds, [Kind::Image, Kind::Video]);
        assert_eq!(q.exts, ["jpg"]);
        assert_eq!(q.min_size, Some(1024 * 1024 * 1024 + 1));
        assert_eq!(q.after, Some(NOW - 7 * 86_400));
        assert_eq!(q.tags, ["Summer trip"]);
        assert_eq!(q.people, ["Ann"]);
        assert!(q.fav);
        assert_eq!(q.within, ["dcim"]);
        assert!(q.problems.is_empty());
        assert!(q.needs_labels());
        assert!(!q.words_only());
        assert!(Query::parse("plain words", NOW).words_only());
    }

    #[test]
    fn sizes_and_ages() {
        assert_eq!(parse_size("10mb"), Some(10 * 1024 * 1024));
        assert_eq!(parse_size("1.5 GB"), Some(1_610_612_736));
        assert_eq!(parse_size("300k"), Some(307_200));
        assert_eq!(parse_size("42"), Some(42));
        assert_eq!(parse_size("huge"), None);
        assert_eq!(parse_age("3h"), Some(3 * 3600));
        assert_eq!(parse_age("2w"), Some(14 * 86_400));
        assert_eq!(parse_age("1y"), Some(365 * 86_400));
        assert_eq!(parse_age("soon"), None);
        // m is minutes, mo is months.
        for s in ["5m", "5min", "5mins", "5 minutes", "5M"] {
            assert_eq!(parse_age(s), Some(300), "{s}");
        }
        for s in ["6mo", "6mon", "6month", "6 months", "6MO"] {
            assert_eq!(parse_age(s), Some(180 * 86_400), "{s}");
        }
        let q = Query::parse("modified:<5m", NOW);
        assert_eq!((q.after, q.before), (Some(NOW - 300), None));
        let q = Query::parse("modified:>6mo -modified:<30m", NOW);
        assert_eq!(q.before, Some(NOW - 180 * 86_400));
        assert_eq!(q.not_dates, [(Some(NOW - 1800), None)]);
        let q = Query::parse("size:<10mb", NOW);
        assert_eq!((q.min_size, q.max_size), (None, Some(10 * 1024 * 1024 - 1)));
        let q = Query::parse("size:1mb..5mb", NOW);
        assert_eq!((q.min_size, q.max_size), (Some(1 << 20), Some(5 << 20)));
        let q = Query::parse("modified:>1y", NOW);
        assert_eq!((q.after, q.before), (None, Some(NOW - 365 * 86_400)));
        let q = Query::parse("size:huge modified:whenever", NOW);
        assert_eq!(q.problems.len(), 2);
        assert!(q.is_empty());
    }

    #[test]
    fn calendar_spans() {
        let (a, b) = parse_span("2026", NOW).unwrap();
        assert_eq!((a, b), (local_day(2026, 1, 1).unwrap(), local_day(2027, 1, 1).unwrap()));
        let (a, b) = parse_span("2025-12", NOW).unwrap();
        assert_eq!((a, b), (local_day(2025, 12, 1).unwrap(), local_day(2026, 1, 1).unwrap()));
        let (a, b) = parse_span("2026-03-05", NOW).unwrap();
        assert!(b - a >= 23 * 3600 && b - a <= 25 * 3600);
        let (a, b) = parse_span("today", NOW).unwrap();
        assert!(a <= NOW && NOW < b);
        assert!(parse_span("13", NOW).is_none());
        let q = Query::parse("modified:<2025", NOW);
        assert_eq!(q.before, Some(local_day(2025, 1, 1).unwrap()));
        let q = Query::parse("changed:2026", NOW);
        assert_eq!(q.after, Some(local_day(2026, 1, 1).unwrap()));
        // Hunt A A5: >= and <= include the named span.
        let q = Query::parse("modified:>=2026-12", NOW);
        assert_eq!((q.after, q.before), (Some(local_day(2026, 12, 1).unwrap()), None));
        let q = Query::parse("modified:>2026-12", NOW);
        assert_eq!(q.after, Some(local_day(2027, 1, 1).unwrap()));
        let q = Query::parse("modified:<=2026", NOW);
        assert_eq!((q.after, q.before), (None, Some(local_day(2027, 1, 1).unwrap())));
        let q = Query::parse("modified:<2026", NOW);
        assert_eq!(q.before, Some(local_day(2026, 1, 1).unwrap()));
        let dec = local_day(2026, 12, 15).unwrap();
        let root = Path::new("");
        assert!(Query::parse("modified:>=2026-12", NOW).matches(&f("a", root, 1, dec)));
        assert!(Query::parse("modified:<=2026", NOW).matches(&f("a", root, 1, dec)));
        assert!(!Query::parse("modified:<2026", NOW).matches(&f("a", root, 1, dec)));
    }

    #[test]
    fn matching() {
        let root = PathBuf::new();
        let deep = PathBuf::from("Photos").join("DCIM").join("2026");
        let q = Query::parse("beach type:image", NOW);
        assert!(q.matches(&f("Beach day.JPG", &root, 10, NOW)));
        assert!(!q.matches(&f("beach.mp4", &root, 10, NOW)));
        assert!(!q.matches(&f("forest.jpg", &root, 10, NOW)));

        let q = Query::parse("-sample \"season 2\"", NOW);
        assert!(q.matches(&f("Show Season 2 E01.mkv", &root, 1, NOW)));
        assert!(!q.matches(&f("Show season 2 sample.mkv", &root, 1, NOW)));
        assert!(!q.matches(&f("Show season 3.mkv", &root, 1, NOW)));

        let q = Query::parse("size:>1gb", NOW);
        assert!(q.matches(&f("big.iso", &root, 2 << 30, NOW)));
        assert!(!q.matches(&f("small.iso", &root, 1 << 20, NOW)));
        // Folders have no size of their own here: a size filter skips them.
        assert!(!q.matches(&Facts { name: "dir", rel_dir: &root, size: 5 << 30, modified: None, is_dir: true, kind: None }));

        let q = Query::parse("modified:<7d", NOW);
        assert!(q.matches(&f("new.txt", &root, 1, NOW - 86_400)));
        assert!(!q.matches(&f("old.txt", &root, 1, NOW - 30 * 86_400)));
        assert!(!q.matches(&Facts { name: "unknown.txt", rel_dir: &root, size: 1, modified: None, is_dir: false, kind: None }));

        let q = Query::parse("in:dcim ext:jpg", NOW);
        assert!(q.matches(&f("a.jpg", &deep, 1, NOW)));
        assert!(!q.matches(&f("a.jpg", &root, 1, NOW)));
        assert!(!q.matches(&f("a.png", &deep, 1, NOW)));
        // A plain listing ignores in: (everything there is "here").
        assert!(q.matches_here(&f("a.jpg", &root, 1, NOW)));

        let q = Query::parse("type:folder photos", NOW);
        assert!(q.matches(&Facts { name: "Photos", rel_dir: &root, size: 0, modified: None, is_dir: true, kind: None }));
        assert!(!q.matches(&f("photos.zip", &root, 1, NOW)));

        // Review C3: two-part extensions, and nothing under 0 bytes.
        assert!(Query::parse("ext:tar.gz", NOW).matches(&f("backup.TAR.GZ", &root, 1, NOW)));
        assert!(!Query::parse("ext:tar.gz", NOW).matches(&f("backup.gz", &root, 1, NOW)));
        assert!(!Query::parse("ext:tar.gz", NOW).matches(&f(".tar.gz", &root, 1, NOW)));
        assert!(!Query::parse("x -ext:tar.gz", NOW).matches(&f("x.tar.gz", &root, 1, NOW)));
        assert_eq!(Query::parse("size:<0", NOW).problems, ["size:<0"]);

        // A known kind beats the extension (a TypeScript .ts isn't a video).
        let code_ts = Facts { name: "index.ts", rel_dir: &root, size: 1, modified: Some(NOW), is_dir: false, kind: Some(Kind::Code) };
        assert!(!Query::parse("type:video", NOW).matches(&code_ts));
        assert!(Query::parse("type:code", NOW).matches(&code_ts));
        assert!(Query::parse("index -type:video", NOW).matches(&code_ts));
        assert!(Query::parse("type:video", NOW).uses_kinds() && Query::parse("x -kind:code", NOW).uses_kinds() && !Query::parse("x", NOW).uses_kinds());

        // Wildcards still work, and filters alone match.
        assert!(Query::parse("*.mkv", NOW).matches(&f("x.mkv", &root, 1, NOW)));
        assert!(Query::parse("type:video", NOW).matches(&f("x.mkv", &root, 1, NOW)));
    }

    #[test]
    fn hints_complete_keys_and_values() {
        let h = hints("beach ty", &[], &[], &[], NOW);
        assert_eq!(h[0].text, "beach type:");
        let h = hints("type:vi", &[], &[], &[], NOW);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].text, "type:video ");
        let tags = vec!["Summer trip".to_string(), "Work".to_string()];
        let h = hints("tag:su", &tags, &[], &[], NOW);
        assert_eq!(h[0].text, "tag:\"Summer trip\" ");
        let h = hints("x in:", &[], &[], &["Movies".into(), "Music".into()], NOW);
        assert_eq!(h.len(), 2);
        assert!(hints("", &[], &[], &[], NOW).len() >= 8);
        assert!(hints("beach ", &[], &[], &[], NOW).is_empty());
        assert!(hints("\"open", &[], &[], &[], NOW).is_empty());
        assert!(hints("size:>1gb", &[], &[], &[], NOW).is_empty());
        let h = hints("-ty", &[], &[], &[], NOW);
        assert_eq!(h[0].text, "-type:");
    }
}
