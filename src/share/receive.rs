//! Receiving a file another trees sent: the offer (accept / decline), then
//! pulling it over HTTP in ranges into Downloads. The download goes into a
//! `.trees-part` file first; if it's interrupted (network, Stop, trees
//! closing) it resumes from what the part file already has.

use std::io::{Read, Seek, SeekFrom, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Hub;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Offer {
    pub id: String,
    /// The sending device's name.
    pub from: String,
    /// Already made safe (no folders).
    pub name: String,
    pub size: u64,
    /// `http://<sender>/s/<token>/file`.
    pub url: String,
}

/// An offer from the JSON another trees posted. The link must point back
/// at the device that sent it, at a share link, nowhere else.
pub fn offer_from(args: &Value, peer: IpAddr) -> Result<Offer, String> {
    let url = args["url"].as_str().ok_or("`url` needed")?;
    if super::server::url_ip(url) != Some(peer) {
        return Err("the link must come from the sending device".into());
    }
    let path = url.strip_prefix("http://").and_then(|r| r.split_once('/')).map(|(_, p)| p).unwrap_or("");
    let token = path.strip_prefix("s/").and_then(|p| p.strip_suffix("/file")).unwrap_or("");
    if !super::links::token_shape_ok(token) {
        return Err("not a trees share link".into());
    }
    let size = args["size"].as_u64().ok_or("`size` needed")?;
    let from = super::clean_label(args["from"].as_str().unwrap_or(""), 40);
    let from = if from.is_empty() { "Another computer".to_string() } else { from };
    let name = super::safe_name(args["name"].as_str().unwrap_or(""));
    Ok(Offer { id: super::links::new_token()[..12].to_string(), from, name, size, url: url.to_string() })
}

#[derive(Clone, Debug, PartialEq)]
pub enum TState {
    Running,
    /// Stopped or failed; Resume picks up from the part file.
    Paused(String),
    Done(PathBuf),
}

pub struct Transfer {
    pub offer: Offer,
    pub part: PathBuf,
    pub dir: PathBuf,
    /// Bytes in the part file so far.
    pub got: AtomicU64,
    pub cancel: AtomicBool,
    /// Why it was stopped, if it wasn't the person.
    why: Mutex<Option<String>>,
    running: AtomicBool,
    state: Mutex<TState>,
}

/// The part file's name: the file's name plus a bit of the link's token, so
/// a resume finds it and two senders' files of the same name don't mix.
pub fn part_path(dir: &Path, offer: &Offer) -> PathBuf {
    let token = offer.url.rsplit('/').nth(1).unwrap_or("x");
    dir.join(format!("{}.{}.trees-part", offer.name, &token[..token.len().min(8)]))
}

impl Transfer {
    pub fn new(offer: Offer, dir: &Path) -> Arc<Transfer> {
        let part = part_path(dir, &offer);
        let got = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        Arc::new(Transfer { offer, part, dir: dir.to_path_buf(), got: AtomicU64::new(got), cancel: AtomicBool::new(false), why: Mutex::new(None), running: AtomicBool::new(false), state: Mutex::new(TState::Running) })
    }

    pub fn paused(offer: Offer, dir: &Path, why: &str) -> Arc<Transfer> {
        let t = Transfer::new(offer, dir);
        t.set(TState::Paused(why.into()));
        t
    }

    pub fn state(&self) -> TState {
        self.state.lock().map(|s| s.clone()).unwrap_or(TState::Paused("?".into()))
    }

    pub(super) fn set(&self, s: TState) {
        if let Ok(mut x) = self.state.lock() {
            *x = s;
        }
    }

    pub fn fraction(&self) -> f32 {
        if self.offer.size == 0 { 1.0 } else { (self.got.load(Ordering::Relaxed) as f64 / self.offer.size as f64).min(1.0) as f32 }
    }

    /// Stops it because of `why`; it can be resumed.
    pub fn stop(&self, why: &str) {
        if let Ok(mut w) = self.why.lock() {
            *w = Some(why.to_string());
        }
        self.cancel.store(true, Ordering::SeqCst);
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

/// What to do with a part file of `part_len` bytes for a file of `total`.
#[derive(Debug, PartialEq)]
pub enum Plan {
    /// Ask for the rest, from this byte.
    From(u64),
    /// It's all there: just finish.
    Complete,
}

pub fn resume_plan(part_len: u64, total: u64) -> Plan {
    match part_len {
        n if n == total => Plan::Complete,
        // Longer than the file (it changed?): start again.
        n if n > total => Plan::From(0),
        n => Plan::From(n),
    }
}

/// Where to write a reply's body in the part file, given what was asked
/// for (`from`) and the reply's status and Content-Range.
pub fn reply_offset(status: u16, content_range: Option<&str>, from: u64, total: u64) -> Result<u64, String> {
    match status {
        206 => {
            let cr = content_range.ok_or("no Content-Range")?;
            let spec = cr.trim().strip_prefix("bytes ").ok_or("odd Content-Range")?;
            let (range, len) = spec.split_once('/').ok_or("odd Content-Range")?;
            let start: u64 = range.split('-').next().and_then(|s| s.parse().ok()).ok_or("odd Content-Range")?;
            if len.parse::<u64>().ok() != Some(total) {
                return Err("the file changed on the other computer".into());
            }
            if start != from {
                return Err("the other computer sent the wrong part".into());
            }
            Ok(from)
        }
        // The whole file: start the part file again.
        200 => Ok(0),
        s => Err(format!("the other computer answered {s}")),
    }
}

/// Starts (or resumes) a transfer in the background. `on_end` runs when it
/// stops, finished or not.
pub fn start(t: Arc<Transfer>, hub: Arc<Hub>, on_end: impl FnOnce() + Send + 'static) {
    if t.running.swap(true, Ordering::SeqCst) {
        return;
    }
    t.cancel.store(false, Ordering::SeqCst);
    if let Ok(mut w) = t.why.lock() {
        *w = None;
    }
    t.set(TState::Running);
    let (mine, my_hub) = (t.clone(), hub.clone());
    let work = move || {
        let (t, hub) = (mine, my_hub);
        // Whatever happens it isn't still running: it couldn't be resumed.
        let whole = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut out = Err(String::new());
            for attempt in 0..3 {
                // Stopped while waiting to try again.
                if attempt > 0 && t.cancel.load(Ordering::SeqCst) {
                    break;
                }
                #[cfg(test)]
                assert!(t.offer.name != tests::CRASHES, "a test's crash");
                out = run(&t, &hub);
                match &out {
                    Ok(_) => break,
                    Err(e) if e.starts_with('!') || t.cancel.load(Ordering::SeqCst) => break,
                    Err(_) if attempt < 2 => std::thread::sleep(Duration::from_secs(2)),
                    Err(_) => {}
                }
            }
            match out {
                Ok(path) => {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    t.set(TState::Done(path));
                    hub.note(format!("Received {name} from {}", t.offer.from));
                }
                Err(e) => {
                    let stopped = || t.why.lock().ok().and_then(|w| w.clone()).unwrap_or_else(|| "Stopped".into());
                    t.set(TState::Paused(if t.cancel.load(Ordering::SeqCst) { stopped() } else { e.trim_start_matches('!').to_string() }))
                }
            }
        }));
        if whole.is_err() {
            t.set(TState::Paused("trees had a problem".into()));
        }
        t.running.store(false, Ordering::SeqCst);
        hub.repaint();
        on_end();
    };
    if !crate::saver::start("share-receive", work) {
        t.set(TState::Paused("the computer is too busy right now".into()));
        t.running.store(false, Ordering::SeqCst);
        hub.repaint();
    }
}

/// One try. Errors starting with `!` aren't worth retrying.
fn run(t: &Transfer, hub: &Hub) -> Result<PathBuf, String> {
    let total = t.offer.size;
    std::fs::create_dir_all(&t.dir).map_err(|e| format!("!can't open Downloads: {e}"))?;
    let have = std::fs::metadata(&t.part).map(|m| m.len()).unwrap_or(0);
    let from = match resume_plan(have, total) {
        Plan::Complete => return super::finish_part(&t.part, &t.dir, &t.offer.name).map_err(|e| format!("!couldn't save: {e}")),
        Plan::From(n) => n,
    };
    // Hold the space for the rest, next to other receives and uploads.
    let mut held = hub.reserve(total - from).ok_or_else(|| format!("!not enough free space in Downloads for {}", crate::entries::human_size(total - from)))?;
    // No redirects: the file comes from the device that offered it or not at all.
    let agent = ureq::AgentBuilder::new().redirects(0).timeout_connect(Duration::from_secs(6)).timeout_read(Duration::from_secs(30)).build();
    let mut req = agent.get(&t.offer.url);
    if from > 0 {
        req = req.set("Range", &format!("bytes={from}-"));
    }
    let resp = match req.call() {
        Ok(r) if (300..400).contains(&r.status()) => return Err("!the other computer pointed somewhere else; stopped".into()),
        Ok(r) => r,
        Err(ureq::Error::Status(404, _)) => return Err("!the link ran out or was taken back".into()),
        Err(ureq::Error::Status(416, _)) => {
            // Asked past the end: the file shrank. Start again next try.
            let _ = std::fs::remove_file(&t.part);
            t.got.store(0, Ordering::Relaxed);
            return Err("the file changed; starting again".into());
        }
        Err(e) => return Err(format!("couldn't reach {}: {e}", t.offer.from)),
    };
    let offset = reply_offset(resp.status(), resp.header("Content-Range"), from, total)?;
    let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&t.part).map_err(|e| format!("!can't write in Downloads: {e}"))?;
    f.set_len(offset).map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
    let mut f = std::io::BufWriter::with_capacity(1 << 20, f);
    let mut body = resp.into_reader().take(total - offset);
    let mut buf = vec![0u8; 256 * 1024];
    let mut at = offset;
    t.got.store(at, Ordering::Relaxed);
    let mut shown = Instant::now();
    loop {
        if t.cancel.load(Ordering::SeqCst) {
            let _ = f.flush();
            return Err("!Stopped".into());
        }
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let _ = f.flush();
                return Err(format!("the connection dropped: {e}"));
            }
        };
        // Stopped while this was on its way: not even that is written.
        if t.cancel.load(Ordering::SeqCst) {
            let _ = f.flush();
            return Err("!Stopped".into());
        }
        f.write_all(&buf[..n]).map_err(|e| format!("!can't write in Downloads: {e}"))?;
        held.wrote(n as u64);
        at += n as u64;
        t.got.store(at, Ordering::Relaxed);
        if shown.elapsed() > Duration::from_millis(150) {
            shown = Instant::now();
            hub.repaint();
        }
    }
    f.flush().map_err(|e| e.to_string())?;
    drop(f);
    if at != total {
        return Err(format!("cut off at {} of {}", crate::entries::human_size(at), crate::entries::human_size(total)));
    }
    super::finish_part(&t.part, &t.dir, &t.offer.name).map_err(|e| format!("!couldn't save: {e}"))
}

// ---------------------------------------------------------------- unfinished downloads

const UNFINISHED: &str = "share_receives.json";

pub fn save_unfinished(cfg: &Path, list: &[Offer]) {
    let file = cfg.join(UNFINISHED);
    if list.is_empty() {
        let _ = std::fs::remove_file(file);
        return;
    }
    let _ = std::fs::create_dir_all(cfg);
    if let Ok(t) = serde_json::to_string_pretty(list) {
        // Write beside it, then swap in: a crash or the installer closing
        // trees mid-write never leaves a cut-off list.
        let tmp = cfg.join(format!("{UNFINISHED}.tmp"));
        if std::fs::write(&tmp, t).is_ok() && std::fs::rename(&tmp, &file).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

pub fn load_unfinished(cfg: &Path) -> Vec<Offer> {
    std::fs::read_to_string(cfg.join(UNFINISHED)).ok().and_then(|t| serde_json::from_str::<Vec<Offer>>(&t).ok()).unwrap_or_default().into_iter().map(|mut o| {
        o.name = super::safe_name(&o.name);
        o
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share::{links, server, test_dir};

    #[test]
    fn resume_picks_up_where_the_part_file_ends() {
        assert_eq!(resume_plan(0, 100), Plan::From(0));
        assert_eq!(resume_plan(40, 100), Plan::From(40));
        assert_eq!(resume_plan(100, 100), Plan::Complete);
        assert_eq!(resume_plan(140, 100), Plan::From(0));
        assert_eq!(reply_offset(206, Some("bytes 40-99/100"), 40, 100), Ok(40));
        assert!(reply_offset(206, Some("bytes 0-99/100"), 40, 100).is_err(), "wrong part");
        assert!(reply_offset(206, Some("bytes 40-120/121"), 40, 100).is_err(), "file changed");
        assert!(reply_offset(206, None, 40, 100).is_err());
        assert_eq!(reply_offset(200, None, 40, 100), Ok(0), "range ignored: start over");
        assert!(reply_offset(500, None, 0, 100).is_err());
    }

    #[test]
    fn offers_must_point_back_at_the_sender() {
        let peer: IpAddr = "192.168.1.7".parse().unwrap();
        let t = links::new_token();
        let ok = serde_json::json!({"from": "Laptop", "name": "../x/clip.mp4", "size": 10, "url": format!("http://192.168.1.7:47640/s/{t}/file")});
        let o = offer_from(&ok, peer).unwrap();
        assert_eq!(o.name, "clip.mp4");
        assert_eq!(o.from, "Laptop");
        let elsewhere = serde_json::json!({"name": "a", "size": 1, "url": format!("http://192.168.1.99:47640/s/{t}/file")});
        assert!(offer_from(&elsewhere, peer).is_err());
        let not_link = serde_json::json!({"name": "a", "size": 1, "url": "http://192.168.1.7:47640/api/info"});
        assert!(offer_from(&not_link, peer).is_err());
        let no_size = serde_json::json!({"name": "a", "url": format!("http://192.168.1.7:47640/s/{t}/file")});
        assert!(offer_from(&no_size, peer).is_err());
        // Hunt B S6: names and sender names can't reorder what the prompt shows.
        let spoof = serde_json::json!({"from": "Mac\u{202E}inim", "name": "photo\u{202E}gpj.exe", "size": 1, "url": format!("http://192.168.1.7:47640/s/{t}/file")});
        let o = offer_from(&spoof, peer).unwrap();
        assert_eq!(o.name, "photogpj.exe");
        assert_eq!(o.from, "Macinim");
        let blank = serde_json::json!({"from": "\u{200B}\u{202E}", "name": "a", "size": 1, "url": format!("http://192.168.1.7:47640/s/{t}/file")});
        assert_eq!(offer_from(&blank, peer).unwrap().from, "Another computer");
    }

    #[test]
    fn an_interrupted_receive_resumes_from_the_part_file() {
        let dir = test_dir("receive");
        let src_dir = dir.join("sender");
        std::fs::create_dir_all(&src_dir).unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
        let src = src_dir.join("movie.bin");
        std::fs::write(&src, &data).unwrap();
        let store = links::LinkStore::load(dir.join("links.json"));
        let hub = Arc::new(Hub::new(store, dir.join("Downloads"), "TESTKEY234", "Sender"));
        let link = hub.links.lock().unwrap().create(&src, links::now_secs(), Some("Receiver".into())).unwrap();
        let (server, addr) = server::serve(hub.clone(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let offer = offer_from(&serde_json::json!({"from": "Sender", "name": "movie.bin", "size": data.len(), "url": format!("http://{addr}/s/{}/file", link.token)}), "127.0.0.1".parse().unwrap()).unwrap();

        // An earlier try got the first 100 000 bytes.
        let downloads = dir.join("Downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::write(downloads.join("movie.bin"), b"someone else's").unwrap();
        let part = part_path(&downloads, &offer);
        std::fs::write(&part, &data[..100_000]).unwrap();

        let t = Transfer::new(offer, &downloads);
        assert_eq!(t.got.load(Ordering::Relaxed), 100_000);
        let (tx, rx) = std::sync::mpsc::channel();
        start(t.clone(), hub.clone(), move || tx.send(()).unwrap());
        rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let TState::Done(path) = t.state() else { panic!("{:?}", t.state()) };
        assert_eq!(path, downloads.join("movie (2).bin"));
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert_eq!(std::fs::read(downloads.join("movie.bin")).unwrap(), b"someone else's");
        assert!(!part.exists());
        // The resume didn't count as a new download.
        assert_eq!(hub.links.lock().unwrap().links[0].downloads, 0);
        server.unblock();
        std::fs::remove_dir_all(&dir).ok();
    }

    pub(super) const CRASHES: &str = "crashes.bin";

    #[test]
    fn a_receive_that_crashed_or_never_began_can_be_resumed() {
        let dir = test_dir("crashed");
        let hub = Arc::new(Hub::new(links::LinkStore::default(), dir.clone(), "TESTKEY234", "Me"));
        let offer = Offer { id: "a".into(), from: "Mac".into(), name: CRASHES.into(), size: 5, url: "http://127.0.0.1:1/s/x/file".into() };
        let t = Transfer::new(offer, &dir);
        let (tx, rx) = std::sync::mpsc::channel();
        start(t.clone(), hub.clone(), move || tx.send(()).unwrap());
        rx.recv_timeout(Duration::from_secs(10)).expect("told that it ended");
        assert_eq!(t.state(), TState::Paused("trees had a problem".into()));
        assert!(!t.is_running());
        crate::saver::tests::NO_THREADS.set(true);
        start(t.clone(), hub, || {});
        crate::saver::tests::NO_THREADS.set(false);
        assert_eq!(t.state(), TState::Paused("the computer is too busy right now".into()));
        assert!(!t.is_running());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The network changed: a running receive pauses, says why, keeps what it
    /// has and can be resumed.
    #[test]
    fn a_network_change_pauses_a_running_receive() {
        let dir = test_dir("moved");
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        // A sender that never stops sending.
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = c.read(&mut buf);
            let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: 1000000000\r\n\r\n");
            while c.write_all(&buf).is_ok() {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let hub = Arc::new(Hub::new(links::LinkStore::default(), dir.clone(), "TESTKEY234", "Me"));
        *hub.fake_free.lock().unwrap() = Some(u64::MAX / 2);
        let offer = Offer { id: "a".into(), from: "Mac".into(), name: "x.bin".into(), size: 1_000_000_000, url: format!("http://{addr}/s/{}/file", links::new_token()) };
        let t = Transfer::new(offer.clone(), &dir);
        let idle = Transfer::paused(Offer { name: "y.bin".into(), ..offer }, &dir, "Paused when trees closed");
        let (tx, rx) = std::sync::mpsc::channel();
        start(t.clone(), hub.clone(), move || tx.send(()).unwrap());
        let until = Instant::now() + Duration::from_secs(10);
        while t.got.load(Ordering::Relaxed) == 0 {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(10));
        }
        crate::share::stop_transfers(&[t.clone(), idle.clone()], crate::share::MOVED);
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(t.state(), TState::Paused(crate::share::MOVED.into()));
        assert_eq!(idle.state(), TState::Paused("Paused when trees closed".into()));
        assert!(!t.is_running() && t.part.exists() && !dir.join("x.bin").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_receive_never_follows_a_redirect() {
        use std::io::BufRead;
        let dir = test_dir("redirect");
        let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        elsewhere.set_nonblocking(true).unwrap();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (addr, target) = (l.local_addr().unwrap(), elsewhere.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten().take(1) {
                let mut r = std::io::BufReader::new(c.try_clone().unwrap());
                let mut line = String::new();
                while r.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                let _ = write!(c, "HTTP/1.1 302 Found\r\nLocation: http://{target}/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        let hub = Hub::new(links::LinkStore::default(), dir.clone(), "TESTKEY234", "Me");
        let offer = Offer { id: "a".into(), from: "Mac".into(), name: "x.bin".into(), size: 5, url: format!("http://{addr}/s/{}/file", links::new_token()) };
        let t = Transfer::new(offer, &dir);
        let e = run(&t, &hub).unwrap_err();
        assert!(e.starts_with('!'), "not retried: {e}");
        assert!(elsewhere.accept().is_err(), "nobody went there");
        assert!(!t.part.exists() && !dir.join("x.bin").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unfinished_downloads_are_remembered() {
        let dir = test_dir("unfinished");
        let o = Offer { id: "a".into(), from: "Mac".into(), name: "x.bin".into(), size: 5, url: "http://10.0.0.2:47640/s/0123456789abcdef0123456789abcdef/file".into() };
        save_unfinished(&dir, &[o.clone()]);
        assert_eq!(load_unfinished(&dir), vec![o.clone()]);
        assert!(!dir.join("share_receives.json.tmp").exists(), "written beside, then swapped in");
        // Saving again replaces the list.
        let o2 = Offer { id: "b".into(), ..o.clone() };
        save_unfinished(&dir, &[o.clone(), o2.clone()]);
        assert_eq!(load_unfinished(&dir), vec![o, o2]);
        save_unfinished(&dir, &[]);
        assert!(load_unfinished(&dir).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
