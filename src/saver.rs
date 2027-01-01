//! Files written and watched on a thread. The window draws on its own thread,
//! and a busy or sleeping disk can hold up even a small file for seconds.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use agent_surface::watch::{Change, Watched};
use serde::{de::DeserializeOwned, Serialize};

#[derive(Default)]
struct Waiting {
    files: Vec<(PathBuf, Vec<u8>)>,
    writing: bool,
    started: bool,
    /// What couldn't be written, for `failed`.
    failed: Vec<String>,
}

struct Saver {
    waiting: Mutex<Waiting>,
    changed: Condvar,
    wake: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

static SAVER: Saver = Saver::new();

/// False if the system has no thread to give; `f` is dropped then.
pub fn start(name: &str, f: impl FnOnce() + Send + 'static) -> bool {
    #[cfg(test)]
    if tests::NO_THREADS.get() {
        return false;
    }
    std::thread::Builder::new().name(name.into()).spawn(f).is_ok()
}

/// Called when there's something for `failed`, so that the window looks.
pub fn when_failed(wake: impl Fn() + Send + Sync + 'static) {
    let _ = SAVER.wake.set(Box::new(wake));
}

/// Writes the file soon; `failed` says if it couldn't be. Of several versions
/// waiting, only the newest is.
pub fn write(path: PathBuf, bytes: Vec<u8>) {
    SAVER.write(path, bytes);
}

/// A file that couldn't be written, and why. Each is told once.
pub fn failed() -> Option<String> {
    SAVER.failed()
}

/// Waits until everything is written or has failed, however long the disk takes.
pub fn finish() {
    SAVER.finish();
}

impl Saver {
    const fn new() -> Saver {
        Saver { waiting: Mutex::new(Waiting { files: Vec::new(), writing: false, started: false, failed: Vec::new() }), changed: Condvar::new(), wake: OnceLock::new() }
    }

    fn write(&'static self, path: PathBuf, bytes: Vec<u8>) {
        let mut w = self.waiting.lock().unwrap();
        match w.files.iter_mut().find(|f| f.0 == path) {
            Some(f) => f.1 = bytes,
            None => w.files.push((path, bytes)),
        }
        if !w.started {
            w.started = start("trees-saver", || self.writer());
            if !w.started {
                // No thread to be had: here, then. Nobody else would.
                for (path, bytes) in std::mem::take(&mut w.files) {
                    self.done(&mut w, try_put(&path, &bytes));
                }
                return;
            }
        }
        self.changed.notify_all();
    }

    fn failed(&self) -> Option<String> {
        self.waiting.lock().unwrap().failed.pop()
    }

    fn finish(&self) {
        let w = self.waiting.lock().unwrap();
        drop(self.changed.wait_while(w, |w| w.writing || !w.files.is_empty()).unwrap());
    }

    fn done(&self, w: &mut Waiting, r: Result<(), String>) {
        if let Err(e) = r {
            w.failed.push(e);
            if let Some(wake) = self.wake.get() {
                wake();
            }
        }
    }

    fn writer(&self) {
        let mut w = self.waiting.lock().unwrap();
        loop {
            if w.files.is_empty() {
                w = self.changed.wait(w).unwrap();
                continue;
            }
            let (path, bytes) = w.files.remove(0);
            w.writing = true;
            drop(w);
            let r = try_put(&path, &bytes);
            w = self.waiting.lock().unwrap();
            w.writing = false;
            self.done(&mut w, r);
            self.changed.notify_all();
        }
    }
}

/// A panic here would leave `finish` waiting forever, or the lock unusable.
fn try_put(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::panic::catch_unwind(|| put(path, bytes)).unwrap_or_else(|_| Err(not_saved(path, "trees had a problem")))
}

/// Beside it first, then in its place: never half a file.
fn put(path: &Path, bytes: &[u8]) -> Result<(), String> {
    #[cfg(test)]
    tests::slow_disk(path);
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, path)).map_err(|e| not_saved(path, e))
}

fn not_saved(path: &Path, why: impl std::fmt::Display) -> String {
    format!("{} wasn't saved: {why}", path.file_name().unwrap_or_default().to_string_lossy())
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

/// Where the file is read and written: a thread, or the window without one.
struct Follower<T> {
    file: Watched<T>,
    /// How many of the file's versions the window was told of.
    told: u64,
    tell: Sender<News<T>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    #[cfg(test)]
    at: PathBuf,
}

impl<T: Serialize + DeserializeOwned + Clone> Follower<T> {
    fn save(&mut self, v: T, seen: u64) {
        #[cfg(test)]
        tests::slow_disk(&self.at);
        // Someone's edit the window hasn't seen yet isn't written over.
        let r = if seen == self.told {
            self.file.value = v;
            self.file.save()
        } else {
            Err("the file was changed meanwhile".into())
        };
        if let Err(e) = r {
            let _ = self.tell.send(News::NotSaved(e));
            (self.wake)();
        }
    }

    fn look(&mut self) {
        let c = self.file.look();
        if let Some(n) = news_of(c, &self.file.value) {
            self.told += u64::from(matches!(n, News::Loaded(_)));
            let _ = self.tell.send(n);
            (self.wake)();
        }
    }

    fn run(mut self, asked: Receiver<Ask<T>>, every: Duration) {
        loop {
            match asked.recv_timeout(every) {
                Ok(Ask::Save(v, seen)) => self.save(v, seen),
                Ok(Ask::Finish(done)) => drop(done),
                Err(RecvTimeoutError::Timeout) => self.look(),
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// A `Watched` file on a thread of its own; `value` is the window's copy.
pub struct Followed<T> {
    pub value: T,
    seen: u64,
    ask: Sender<Ask<T>>,
    news: Receiver<News<T>>,
    tell: Sender<News<T>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    /// No thread to be had: done here, then, looking when `poll` is called.
    here: Option<Follower<T>>,
    every: Duration,
    looked: Instant,
}

impl<T: Serialize + DeserializeOwned + Clone + Send + 'static> Followed<T> {
    /// Reads the file now (trees is only starting), then follows it.
    pub fn open(path: &Path, default: T, every: Duration, wake: impl Fn() + Send + Sync + 'static) -> Followed<T> {
        let (file, first) = Watched::open(path, default);
        let value = file.value.clone();
        let (ask, asked) = channel();
        let (tell, news) = channel();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        // What the file is like at the start waits for the first `poll`.
        let first = news_of(first, &file.value);
        let told = u64::from(matches!(first, Some(News::Loaded(_))));
        let _ = first.map(|n| tell.send(n));
        let follower = Follower {
            file,
            told,
            tell: tell.clone(),
            wake: wake.clone(),
            #[cfg(test)]
            at: path.to_path_buf(),
        };
        // Handed over once the thread is there: a failed start would drop it.
        let (give, given) = channel::<Follower<T>>();
        let started = start("trees-layout", move || {
            if let Ok(f) = given.recv() {
                f.run(asked, every);
            }
        });
        let here = if started { give.send(follower).err().map(|e| e.0) } else { Some(follower) };
        Followed { value, seen: 0, ask, news, tell, wake, here, every, looked: Instant::now() }
    }

    /// What happened to the file since the last call. `value` has it already.
    pub fn poll(&mut self) -> Option<News<T>> {
        if let Some(f) = self.here.as_mut().filter(|_| self.looked.elapsed() >= self.every) {
            self.looked = Instant::now();
            f.look();
        }
        let n = self.news.try_recv().ok()?;
        if let News::Loaded(v) = &n {
            self.seen += 1;
            self.value = v.clone();
        }
        Some(n)
    }

    /// Writes `value` soon, every version in turn; `poll` says if that failed.
    pub fn save(&mut self) {
        if let Some(f) = &mut self.here {
            f.save(self.value.clone(), self.seen);
        } else if self.ask.send(Ask::Save(self.value.clone(), self.seen)).is_err() {
            let _ = self.tell.send(News::NotSaved("trees can't write it until it's started again".into()));
            (self.wake)();
        }
    }

    /// Waits until what was saved is written or has failed, however long the
    /// disk takes.
    pub fn finish(&self) {
        let (done, wait) = channel::<()>();
        // Without a thread `save` has done it already.
        if self.here.is_none() && self.ask.send(Ask::Finish(done)).is_ok() {
            // Ends when the thread lets go of its side.
            let _ = wait.recv();
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::cell::Cell;

    const SLOW: Duration = Duration::from_millis(700);

    thread_local! {
        /// Stands in for a system that has no thread to give to this one.
        pub static NO_THREADS: Cell<bool> = const { Cell::new(false) };
    }

    /// Every write to a slow disk.
    static PUTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    /// Stands in for a disk that's busy or waking up.
    pub fn slow_disk(p: &Path) {
        assert!(!p.to_string_lossy().contains("panics"), "for the test");
        if p.to_string_lossy().contains("slowdisk") {
            PUTS.lock().unwrap().push(p.to_path_buf());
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
        let puts = PUTS.lock().unwrap().iter().filter(|p| **p == f).count();
        assert!(puts < 3, "only the newest of those waiting is written, not all {puts}");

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
        l.finish();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "n = 5", "the window wrote over the edit");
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

    #[test]
    fn without_a_thread_the_layout_is_saved_and_followed_all_the_same() {
        let d = folder("nothread");
        let p = d.join("layout.toml");
        NO_THREADS.set(true);
        let mut l = Followed::open(&p, map(1), Duration::from_millis(20), || {});
        NO_THREADS.set(false);
        l.value = map(2);
        l.save();
        l.finish();
        assert_eq!(std::fs::read_to_string(&p).unwrap().trim(), "n = 2");
        assert!(l.poll().is_none());
        std::fs::write(&p, "n = 55").unwrap();
        assert!(matches!(next(&mut l), News::Loaded(v) if v == map(55)));
        let _ = std::fs::remove_dir_all(&d);
    }

    fn saver() -> &'static Saver {
        Box::leak(Box::new(Saver::new()))
    }

    #[test]
    fn without_a_thread_files_are_written_all_the_same() {
        let (d, s) = (folder("here"), saver());
        NO_THREADS.set(true);
        s.write(d.join("a.json"), b"1".to_vec());
        s.write(d.join("a.toml"), b"2".to_vec());
        s.write(d.join("panics.json"), b"3".to_vec());
        NO_THREADS.set(false);
        assert_eq!((std::fs::read(d.join("a.json")).unwrap(), std::fs::read(d.join("a.toml")).unwrap()), (b"1".to_vec(), b"2".to_vec()));
        assert!(s.failed().is_some_and(|f| f.starts_with("panics.json wasn't saved: ")));
        // A thread now: everything still works.
        s.write(d.join("a.json"), b"4".to_vec());
        s.finish();
        assert_eq!((std::fs::read(d.join("a.json")).unwrap(), s.failed()), (b"4".to_vec(), None));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failed_write_wakes_the_window_and_closing_doesnt_hang() {
        let (d, s) = (folder("wakes"), saver());
        let (tell, woken) = channel();
        let _ = s.wake.set(Box::new(move || {
            let _ = tell.send(());
        }));
        s.write(d.join("a.json"), b"1".to_vec());
        s.finish();
        assert!(woken.try_recv().is_err(), "nothing to say");
        s.write(d.join("panics.json"), b"2".to_vec());
        woken.recv_timeout(Duration::from_secs(10)).expect("the window isn't told");
        assert!(s.failed().is_some());
        let (done, wait) = channel();
        std::thread::spawn(move || {
            s.finish();
            let _ = done.send(());
        });
        wait.recv_timeout(Duration::from_secs(10)).expect("closing waits forever");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_change_that_cannot_be_written_is_told() {
        // The thread is gone: a panic there.
        let d = folder("untold");
        let p = d.join("layout.toml");
        let mut l = Followed::open(&p, map(1), Duration::from_millis(20), || panic!("for the test"));
        std::fs::write(&p, "n = 5").unwrap();
        assert!(matches!(next(&mut l), News::Loaded(_)));
        l.wake = Arc::new(|| {});
        let t = Instant::now();
        while l.ask.send(Ask::Finish(channel().0)).is_ok() {
            assert!(t.elapsed() < Duration::from_secs(10), "the thread is still there");
            std::thread::sleep(Duration::from_millis(5));
        }
        l.save();
        l.finish();
        assert!(matches!(next(&mut l), News::NotSaved(_)));

        // A folder that can't be made: a file has its name.
        write(p.join("untold.json"), b"x".to_vec());
        finish();
        let told = std::iter::from_fn(failed).find(|f| f.starts_with("untold.json wasn't saved: "));
        assert!(told.is_some());
        let _ = std::fs::remove_dir_all(&d);
    }
}
