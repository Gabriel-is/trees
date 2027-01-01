//! Files written and watched on a thread. The window draws on its own thread,
//! and a busy or sleeping disk can hold up even a small file for seconds.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use agent_surface::watch::{Change, Watched};
use serde::{de::DeserializeOwned, Serialize};

#[derive(Default)]
struct Waiting {
    files: Vec<(PathBuf, Vec<u8>)>,
    writing: bool,
    started: bool,
}

static WAITING: Mutex<Waiting> = Mutex::new(Waiting { files: Vec::new(), writing: false, started: false });
static CHANGED: Condvar = Condvar::new();

/// Writes the file soon. Of several versions waiting, only the newest is.
pub fn write(path: PathBuf, bytes: Vec<u8>) {
    let mut w = WAITING.lock().unwrap();
    match w.files.iter_mut().find(|f| f.0 == path) {
        Some(f) => f.1 = bytes,
        None => w.files.push((path, bytes)),
    }
    if !w.started {
        w.started = std::thread::Builder::new().name("trees-saver".into()).spawn(writer).is_ok();
        if !w.started {
            // No thread to be had: here, then. Nobody else would.
            for (path, bytes) in std::mem::take(&mut w.files) {
                put(&path, &bytes);
            }
            return;
        }
    }
    CHANGED.notify_all();
}

/// Waits until everything is written, however long the disk takes: giving up
/// would lose a change without anyone knowing.
pub fn finish() {
    let w = WAITING.lock().unwrap();
    drop(CHANGED.wait_while(w, |w| w.writing || !w.files.is_empty()).unwrap());
}

fn writer() {
    let mut w = WAITING.lock().unwrap();
    loop {
        if w.files.is_empty() {
            w = CHANGED.wait(w).unwrap();
            continue;
        }
        let (path, bytes) = w.files.remove(0);
        w.writing = true;
        drop(w);
        put(&path, &bytes);
        w = WAITING.lock().unwrap();
        w.writing = false;
        CHANGED.notify_all();
    }
}

/// Beside it first, then in its place: never half a file.
fn put(path: &Path, bytes: &[u8]) {
    #[cfg(test)]
    tests::slow_disk(path);
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

enum Ask<T> {
    /// The window's version, and how many of the file's it had seen by then.
    Save(T, u64),
    /// Dropped once everything asked before this is done.
    Finish(#[allow(dead_code)] Sender<()>),
}

pub enum News<T> {
    /// The file changed: this is what it says.
    Loaded(T),
    /// It changed but can't be used: why.
    Broken(String),
    NotSaved(String),
}

fn news_of<T: Clone>(c: Change, value: &T) -> Option<News<T>> {
    match c {
        Change::None => None,
        Change::Loaded => Some(News::Loaded(value.clone())),
        Change::Broken(e) => Some(News::Broken(e)),
    }
}

/// A `Watched` file on a thread of its own; `value` is the window's copy.
pub struct Followed<T> {
    pub value: T,
    seen: u64,
    ask: Sender<Ask<T>>,
    news: Receiver<News<T>>,
}

impl<T: Serialize + DeserializeOwned + Clone + Send + 'static> Followed<T> {
    /// Reads the file now (trees is only starting), then follows it.
    pub fn open(path: &Path, default: T, every: Duration, wake: impl Fn() + Send + 'static) -> Followed<T> {
        let (mut file, first) = Watched::open(path, default);
        let value = file.value.clone();
        let (ask, asked) = channel();
        let (tell, news) = channel();
        // What the file is like at the start waits for the first `poll`.
        let first = news_of(first, &file.value);
        let mut told = u64::from(matches!(first, Some(News::Loaded(_))));
        let _ = first.map(|n| tell.send(n));
        #[cfg(test)]
        let at = path.to_path_buf();
        let run = move || {
            loop {
                match asked.recv_timeout(every) {
                    Ok(Ask::Save(v, seen)) => {
                        #[cfg(test)]
                        tests::slow_disk(&at);
                        // Someone's edit the window hasn't seen yet isn't written over.
                        let r = if seen == told {
                            file.value = v;
                            file.save()
                        } else {
                            Err("the file was changed meanwhile".into())
                        };
                        if let Err(e) = r {
                            let _ = tell.send(News::NotSaved(e));
                            wake();
                        }
                    }
                    Ok(Ask::Finish(done)) => drop(done),
                    Err(RecvTimeoutError::Timeout) => {
                        let c = file.look();
                        if let Some(n) = news_of(c, &file.value) {
                            told += u64::from(matches!(n, News::Loaded(_)));
                            let _ = tell.send(n);
                            wake();
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        };
        let _ = std::thread::Builder::new().name("trees-layout".into()).spawn(run);
        Followed { value, seen: 0, ask, news }
    }

    /// What happened to the file since the last call. `value` has it already.
    pub fn poll(&mut self) -> Option<News<T>> {
        let n = self.news.try_recv().ok()?;
        if let News::Loaded(v) = &n {
            self.seen += 1;
            self.value = v.clone();
        }
        Some(n)
    }

    /// Writes `value` soon; `poll` says if that failed.
    pub fn save(&self) {
        let _ = self.ask.send(Ask::Save(self.value.clone(), self.seen));
    }

    /// Waits until what was saved is written, however long the disk takes.
    pub fn finish(&self) {
        let (done, wait) = channel::<()>();
        if self.ask.send(Ask::Finish(done)).is_ok() {
            // Ends when the thread lets go of its side.
            let _ = wait.recv();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const SLOW: Duration = Duration::from_millis(700);

    /// Stands in for a disk that's busy or waking up.
    pub fn slow_disk(p: &Path) {
        if p.to_string_lossy().contains("slowdisk") {
            std::thread::sleep(SLOW);
        }
    }

    fn folder(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("trees-saver-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    type Map = std::collections::BTreeMap<String, u32>;

    fn map(n: u32) -> Map {
        [("n".to_string(), n)].into()
    }

    fn next(f: &mut Followed<Map>) -> News<Map> {
        let t = Instant::now();
        loop {
            if let Some(n) = f.poll() {
                return n;
            }
            assert!(t.elapsed() < Duration::from_secs(10), "no news");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn saving_never_waits_for_the_disk() {
        let d = folder("slowdisk");
        let f = d.join("new").join("settings.json");
        let t = Instant::now();
        for n in 1..=3 {
            write(f.clone(), format!("version {n}").into_bytes());
        }
        assert!(t.elapsed() < SLOW / 2, "{:?}", t.elapsed());
        assert!(!f.exists(), "it can't be done yet");
        finish();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "version 3");

        let p = d.join("layout.toml");
        let mut l = Followed::open(&p, map(1), Duration::from_millis(20), || {});
        l.value = map(2);
        let t = Instant::now();
        l.save();
        assert!(l.poll().is_none() && t.elapsed() < SLOW / 2, "{:?}", t.elapsed());
        assert!(!p.exists(), "it can't be done yet");
        l.finish();
        assert_eq!(std::fs::read_to_string(&p).unwrap().trim(), "n = 2");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_edit_from_outside_arrives_and_is_not_written_over() {
        let d = folder("edit");
        let p = d.join("layout.toml");
        let mut l = Followed::open(&p, map(1), Duration::from_millis(20), || {});
        std::fs::write(&p, "n = 5").unwrap();
        // It's known on the thread, but the window hasn't looked.
        std::thread::sleep(Duration::from_millis(400));
        l.value = map(2);
        l.save();
        assert!(matches!(next(&mut l), News::Loaded(v) if v == map(5)));
        assert!(matches!(next(&mut l), News::NotSaved(_)));
        assert_eq!((l.value.clone(), std::fs::read_to_string(&p).unwrap().as_str()), (map(5), "n = 5"));
        // Seen now: the next one is written.
        l.value = map(6);
        l.save();
        l.finish();
        assert!(l.poll().is_none());
        assert_eq!(std::fs::read_to_string(&p).unwrap().trim(), "n = 6");
        std::fs::write(&p, "n = ").unwrap();
        assert!(matches!(next(&mut l), News::Broken(_)));
        assert_eq!(l.value, map(6), "a broken file changes nothing");
        let _ = std::fs::remove_dir_all(&d);
    }
}
