//! The sharing server: share-link pages and downloads (with HTTP Range),
//! offers from other trees, the phone page and its uploads.
//!
//! Routes:
//! - `GET /s/<token>`        the download page (no key: the token is the key)
//! - `GET /s/<token>/file`   the file itself, streamed, Range supported
//! - `GET /phone?k=<key>`    the phone page (sets a cookie so it stays signed in)
//! - `GET /api/info`, `GET /api/links`, `POST /api/offer`, `PUT /api/upload?name=`
//!   need the home key (`X-Trees-Key` header; GETs may use the phone's cookie)

use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub use super::http::Server;
use super::http::{Method, Request, Response};
use super::{links, pages, pair, Hub};

pub const KEY_HEADER: &str = "X-Trees-Key";
/// Offers waiting for Accept / Decline at most.
pub const MAX_OFFERS: usize = 20;
const COOKIE: &str = "trees_key";

/// Starts serving on `addr` (a fixed pool of workers, see `http`).
pub fn serve(hub: Arc<Hub>, addr: SocketAddr) -> anyhow::Result<(Arc<Server>, SocketAddr)> {
    let server = super::http::serve(addr, Arc::new(move |req: &mut Request<'_>| handle(&hub, req)))?;
    let bound = server.server_addr();
    Ok((server, bound))
}

fn json_reply(status: u16, v: Value) -> Response {
    Response::new(status, v.to_string().into_bytes()).with_header("Content-Type", "application/json").with_header("Cache-Control", "no-store")
}

fn html_reply(status: u16, body: String) -> Response {
    Response::new(status, body.into_bytes())
        .with_header("Content-Type", "text/html; charset=utf-8")
        .with_header("Cache-Control", "no-store")
        .with_header("Referrer-Policy", "no-referrer")
        .with_header("X-Content-Type-Options", "nosniff")
        .with_header("X-Frame-Options", "DENY")
}

pub fn query(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (k == key).then(|| percent_decode(v))
    })
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h * 16 + l);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// RFC 5987 encoding for a download's file name.
fn percent_encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn get_header(req: &Request<'_>, name: &str) -> Option<String> {
    req.header(name).map(str::to_string)
}

fn cookie(req: &Request<'_>, name: &str) -> Option<String> {
    get_header(req, "Cookie")?.split(';').find_map(|c| {
        let (k, v) = c.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

/// `bytes=a-b` → (start, end inclusive) within `len`. One range only.
pub fn parse_range(h: &str, len: u64) -> Option<(u64, u64)> {
    let spec = h.trim().strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    let last = len.checked_sub(1)?;
    let (start, end) = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 {
            return None;
        }
        (len.saturating_sub(n), last)
    } else {
        let s: u64 = a.parse().ok()?;
        let e = if b.is_empty() { last } else { b.parse::<u64>().ok()?.min(last) };
        (s, e)
    };
    (start <= end && end < len).then_some((start, end))
}

/// A small JSON body (pairing, offers): at most 64 KB is read.
fn small_json(req: &mut Request<'_>) -> Value {
    let mut body = String::new();
    let _ = req.body().take(1 << 16).read_to_string(&mut body);
    serde_json::from_str(&body).unwrap_or_else(|_| json!({}))
}

fn handle(hub: &Hub, req: &mut Request<'_>) -> Response {
    let ip = req.remote_addr().ip();
    // Only this computer and devices on the subnet the server listens on
    // (not every private address: a VPN's or a WSL switch's network isn't
    // home), and only while sharing is on.
    if !super::peer_ok_on(ip, req.local_addr().ip(), &super::local_subnets()) {
        return json_reply(403, json!({"error": "home network only"}));
    }
    if !hub.on.load(Ordering::SeqCst) {
        return json_reply(503, json!({"error": "sharing is off"}));
    }
    if hub.guard.lock().is_ok_and(|g| g.blocked(ip, Instant::now())) {
        return json_reply(429, json!({"error": "too many wrong tries; wait a while"}));
    }
    let url = req.url().to_string();
    let route = url.split('?').next().unwrap_or("").to_string();
    if route == "/favicon.ico" {
        return Response::new(404, Vec::new());
    }
    // Share links carry their own token. Reading only.
    if let Some(rest) = route.strip_prefix("/s/") {
        if !matches!(req.method(), Method::Get | Method::Head) {
            return Response::new(405, Vec::new()).with_header("Allow", "GET, HEAD");
        }
        if hub.guard.lock().is_ok_and(|g| g.links_blocked(ip, Instant::now())) {
            return json_reply(429, json!({"error": "too many links that don't exist; wait a while"}));
        }
        let (token, file) = match rest.split_once('/') {
            Some((t, "file")) => (t, true),
            Some(_) => ("", false),
            None => (rest, false),
        };
        let link = hub.links.lock().ok().and_then(|l| l.get(token, links::now_secs()).cloned());
        let Some(link) = link.filter(|l| l.path.is_file()) else {
            // A dead or mistyped link locks only links, and leniently.
            if let Ok(mut g) = hub.guard.lock() {
                g.link_miss(ip, Instant::now());
            }
            return html_reply(404, pages::gone_page());
        };
        if file {
            return serve_file(hub, req, &link);
        }
        let size = std::fs::metadata(&link.path).map(|m| m.len()).unwrap_or(link.size);
        return html_reply(200, pages::download_page(&link.name, size, &format!("/s/{}/file", link.token), &hub.name(), link.expires));
    }
    // Pairing with another trees and proving a pairing: no home key (that's
    // the point), each answer checked against what this trees holds.
    let method = req.method().clone();
    match (&method, route.as_str()) {
        (Method::Post, "/api/pair/hello") => {
            let args = small_json(req);
            return match pair::on_hello(hub, &args, ip) {
                Ok(v) => json_reply(200, v),
                Err((code, e)) => {
                    fail(hub, ip);
                    json_reply(code, json!({"error": e}))
                }
            };
        }
        (Method::Post, "/api/pair/reveal") => {
            let args = small_json(req);
            return match pair::on_reveal(hub, &args, ip) {
                Ok(v) => json_reply(200, v),
                Err((code, e)) => {
                    fail(hub, ip);
                    json_reply(code, json!({"error": e}))
                }
            };
        }
        (Method::Get, "/api/peer/prove") => {
            return match pair::prove(hub, &query(&url, "from").unwrap_or_default(), &query(&url, "nonce").unwrap_or_default()) {
                Some(v) => json_reply(200, v),
                None => {
                    fail(hub, ip);
                    json_reply(401, json!({"error": "not paired"}))
                }
            };
        }
        _ => {}
    }
    let key = hub.key();
    if route == "/phone" {
        let from_query = query(&url, "k").filter(|k| !key.is_empty() && super::same(k.trim(), &key));
        let from_cookie = cookie(req, COOKIE).filter(|k| !key.is_empty() && super::same(k, &key));
        if from_query.is_none() && from_cookie.is_none() {
            fail(hub, ip);
            return html_reply(401, pages::pair_page());
        }
        let mut resp = html_reply(200, pages::phone_page(&hub.name(), &key));
        if from_query.is_some() {
            resp = resp.with_header("Set-Cookie", &format!("{COOKIE}={key}; Path=/; HttpOnly; SameSite=Strict; Max-Age=2592000"));
        }
        return resp;
    }
    // An offer signed by a paired trees (it never sends the home key).
    if method == Method::Post && route == "/api/offer" && req.header(pair::PEER_HEADER).is_some() {
        let mut body = String::new();
        let _ = req.body().take(1 << 16).read_to_string(&mut body);
        let h = |n: &str| req.header(n).unwrap_or("").to_string();
        let peer = match pair::check_signed(hub, &h(pair::PEER_HEADER), &h(pair::TIME_HEADER), &h(pair::NONCE_HEADER), &h(pair::SIG_HEADER), &body) {
            Ok(p) => p,
            Err(e) => {
                fail(hub, ip);
                return json_reply(401, json!({"error": e}));
            }
        };
        let mut args: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
        // The name the user saw when pairing, not whatever is claimed now.
        args["from"] = json!(peer.name);
        return take_offer(hub, &args, ip);
    }
    // Everything else needs the key: the header, or (for reading) the phone's cookie.
    let by_header = get_header(req, KEY_HEADER).is_some_and(|k| !key.is_empty() && super::same(k.trim(), &key));
    let by_cookie = method == Method::Get && cookie(req, COOKIE).is_some_and(|k| !key.is_empty() && super::same(&k, &key));
    if !by_header && !by_cookie {
        fail(hub, ip);
        // Slow down guessing.
        std::thread::sleep(Duration::from_millis(300));
        return json_reply(401, json!({"error": "home key needed"}));
    }
    match (method, route.as_str()) {
        (Method::Get, "/api/info") => json_reply(200, json!({"name": hub.name(), "app": "trees", "version": env!("CARGO_PKG_VERSION")})),
        (Method::Get, "/api/links") => {
            let now = links::now_secs();
            let items: Vec<Value> = hub
                .links
                .lock()
                .map(|l| l.live(now))
                .unwrap_or_default()
                .into_iter()
                .filter(|l| l.sent_to.is_none() && l.path.is_file())
                .map(|l| json!({"name": l.name, "size": l.size, "url": format!("/s/{}", l.token), "expires": l.expires}))
                .collect();
            json_reply(200, json!({"links": items}))
        }
        // Older trees still send the home key with an offer.
        (Method::Post, "/api/offer") => {
            let args = small_json(req);
            take_offer(hub, &args, ip)
        }
        (Method::Put, "/api/upload") => {
            let name = super::safe_name(&query(&url, "name").unwrap_or_default());
            match upload(hub, req, &name) {
                Ok(saved) => {
                    let shown = saved.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(name);
                    hub.note(format!("Received {shown} from a phone (in Downloads)"));
                    json_reply(200, json!({"ok": true, "name": shown}))
                }
                Err((code, e)) => json_reply(code, json!({"error": e})),
            }
        }
        _ => json_reply(404, json!({"error": "no such thing here"})),
    }
}

fn take_offer(hub: &Hub, args: &Value, ip: IpAddr) -> Response {
    match super::receive::offer_from(args, ip) {
        Ok(offer) => {
            let taken = hub.offers.lock().is_ok_and(|mut o| {
                o.retain(|x| x.url != offer.url);
                let room = o.len() < MAX_OFFERS;
                if room {
                    o.push(offer);
                }
                room
            });
            if !taken {
                // Say so: the sender would otherwise wait for an answer forever.
                return json_reply(429, json!({"error": "too many offers waiting here; try again later"}));
            }
            hub.repaint();
            json_reply(200, json!({"ok": true}))
        }
        Err(e) => json_reply(400, json!({"error": e})),
    }
}

fn fail(hub: &Hub, ip: IpAddr) {
    if let Ok(mut g) = hub.guard.lock() {
        g.fail(ip, Instant::now());
    }
}

fn serve_file(hub: &Hub, req: &Request<'_>, link: &links::Link) -> Response {
    let Ok(mut f) = std::fs::File::open(&link.path) else {
        return html_reply(404, pages::gone_page());
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    // Several ranges at once: answer with the whole file (allowed, and safer
    // than sending only the first part as if it were all that was asked).
    let range = get_header(req, "Range").filter(|h| !h.contains(',')).map(|h| parse_range(&h, len));
    let (status, start, end) = match range {
        Some(Some((s, e))) => (206, s, e),
        // A range that can't be met.
        Some(None) if len > 0 => {
            return Response::new(416, Vec::new()).with_header("Content-Range", &format!("bytes */{len}"));
        }
        _ => (200, 0, len.saturating_sub(1)),
    };
    if f.seek(SeekFrom::Start(start)).is_err() {
        return json_reply(500, json!({"error": "can't read"}));
    }
    // A download counts when it starts from the beginning (resumes don't).
    if start == 0 && *req.method() == Method::Get {
        if let Ok(mut l) = hub.links.lock() {
            l.count_download(&link.token);
        }
        hub.repaint();
    }
    let n = if len == 0 { 0 } else { end - start + 1 };
    let mut resp = Response::stream(status, Box::new(f.take(n)), n)
        .with_header("Content-Type", "application/octet-stream")
        .with_header("Accept-Ranges", "bytes")
        .with_header("Content-Disposition", &format!("attachment; filename*=UTF-8''{}", percent_encode(&link.name)))
        .with_header("X-Content-Type-Options", "nosniff")
        .with_header("Cache-Control", "no-store");
    if status == 206 {
        resp = resp.with_header("Content-Range", &format!("bytes {start}-{end}/{len}"));
    }
    resp
}

/// A phone's upload: the raw body, streamed into Downloads under a new name.
/// The space is reserved first, so uploads running at the same time can't
/// together fill the drive; the part file is ours and goes if anything fails.
fn upload(hub: &Hub, req: &mut Request<'_>, name: &str) -> Result<std::path::PathBuf, (u16, String)> {
    let Some(len) = req.body_length() else {
        return Err((411, "the upload needs a length".into()));
    };
    let dir = &hub.downloads;
    std::fs::create_dir_all(dir).map_err(|e| (500, format!("can't open Downloads: {e}")))?;
    let mut reserved = hub.reserve(len).ok_or_else(|| (507, format!("not enough free space for {}", crate::entries::human_size(len))))?;
    let part = dir.join(format!(".{}{}", &links::new_token()[..12], super::UPLOAD_PART_EXT));
    let written = (|| -> std::io::Result<u64> {
        let mut out = std::io::BufWriter::with_capacity(1 << 20, std::fs::OpenOptions::new().write(true).create_new(true).open(&part)?);
        let mut buf = vec![0u8; 256 * 1024];
        let mut n = 0u64;
        loop {
            let got = req.read_body(&mut buf)?;
            if got == 0 {
                break;
            }
            out.write_all(&buf[..got])?;
            n += got as u64;
            reserved.wrote(got as u64);
        }
        out.flush()?;
        Ok(n)
    })();
    let result = match written {
        Ok(n) if n == len => super::finish_part(&part, dir, name).map_err(|e| (500, format!("couldn't save: {e}"))),
        Ok(_) | Err(_) => Err((400, "the upload was cut off".into())),
    };
    if result.is_err() {
        // Our own half-written file.
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// The address part of `http://host:port/...`.
pub fn url_ip(url: &str) -> Option<IpAddr> {
    let rest = url.strip_prefix("http://")?;
    let host = rest.split(['/', '?']).next()?;
    let ip = host.rsplit_once(':').map_or(host, |(h, _)| h).trim_matches(['[', ']']);
    ip.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share::{test_dir, Hub};

    #[test]
    fn ranges_are_read_like_browsers_send_them() {
        assert_eq!(parse_range("bytes=0-", 100), Some((0, 99)));
        assert_eq!(parse_range("bytes=10-19", 100), Some((10, 19)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=-500", 100), Some((0, 99)));
        assert_eq!(parse_range("bytes=90-500", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("bytes=20-10", 100), None);
        assert_eq!(parse_range("bytes=-0", 100), None);
        assert_eq!(parse_range("bytes=0-", 0), None);
        assert_eq!(parse_range("items=0-1", 100), None);
        assert_eq!(parse_range("bytes=abc-", 100), None);
    }

    #[test]
    fn queries_decode() {
        assert_eq!(query("/api/upload?name=My%20Clip.mp4&x=1", "name").as_deref(), Some("My Clip.mp4"));
        assert_eq!(query("/phone?k=ABC", "k").as_deref(), Some("ABC"));
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%e2%9c%93"), "\u{2713}");
        assert_eq!(url_ip("http://192.168.1.5:47640/s/abc/file"), Some("192.168.1.5".parse().unwrap()));
        assert_eq!(url_ip("https://192.168.1.5/"), None);
    }

    fn start_test_hub(name: &str) -> (Arc<Hub>, Arc<Server>, SocketAddr, std::path::PathBuf) {
        let dir = test_dir(name);
        let store = links::LinkStore::load(dir.join("share_links.json"));
        let hub = Arc::new(Hub::new(store, dir.join("Downloads"), "TESTKEY234", "Test PC"));
        let (server, addr) = serve(hub.clone(), "127.0.0.1:0".parse().unwrap()).unwrap();
        (hub, server, addr, dir)
    }

    #[test]
    fn a_share_link_serves_exactly_its_file_with_ranges() {
        let (hub, server, addr, dir) = start_test_hub("serve");
        let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let f = dir.join("big.bin");
        std::fs::write(&f, &data).unwrap();
        let link = hub.links.lock().unwrap().create(&f, 3600, links::now_secs(), None).unwrap();
        let base = format!("http://{addr}");

        // The page names the file and never the folder.
        let page = ureq::get(&format!("{base}/s/{}", link.token)).call().unwrap().into_string().unwrap();
        assert!(page.contains("big.bin"));
        assert!(!page.contains(&dir.display().to_string()));

        // A range.
        let r = ureq::get(&format!("{base}/s/{}/file", link.token)).set("Range", "bytes=1000-1999").call().unwrap();
        assert_eq!(r.status(), 206);
        assert_eq!(r.header("Content-Range"), Some("bytes 1000-1999/200000"));
        let mut got = Vec::new();
        r.into_reader().read_to_end(&mut got).unwrap();
        assert_eq!(got, &data[1000..2000]);

        // The whole file, counted once (the range above didn't count).
        let mut all = Vec::new();
        ureq::get(&format!("{base}/s/{}/file", link.token)).call().unwrap().into_reader().read_to_end(&mut all).unwrap();
        assert_eq!(all, data);
        assert_eq!(hub.links.lock().unwrap().get(&link.token, links::now_secs()).unwrap().downloads, 1);

        // Unknown tokens, paths in place of tokens, and revoked links get nothing.
        for bad in ["/s/0123456789abcdef0123456789abcdef/file", "/s/..%2F..%2Fbig.bin/file", "/s/../big.bin", "/big.bin"] {
            match ureq::get(&format!("{base}{bad}")).call() {
                Err(ureq::Error::Status(code, _)) => assert!(code == 404 || code == 401, "{bad}: {code}"),
                other => panic!("{bad} answered {:?}", other.map(|r| r.status())),
            }
        }
        hub.links.lock().unwrap().revoke(&link.token);
        assert!(matches!(ureq::get(&format!("{base}/s/{}/file", link.token)).call(), Err(ureq::Error::Status(404, _))));

        server.unblock();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn everything_else_needs_the_key_and_off_means_off() {
        let (hub, server, addr, dir) = start_test_hub("key");
        let base = format!("http://{addr}");
        assert!(matches!(ureq::get(&format!("{base}/api/info")).call(), Err(ureq::Error::Status(401, _))));
        assert!(matches!(ureq::get(&format!("{base}/api/info")).set(KEY_HEADER, "WRONGKEY99").call(), Err(ureq::Error::Status(401, _))));
        assert!(matches!(ureq::get(&format!("{base}/phone?k=nope")).call(), Err(ureq::Error::Status(401, _))));
        let ok = ureq::get(&format!("{base}/api/info")).set(KEY_HEADER, "TESTKEY234").call().unwrap();
        assert_eq!(ok.status(), 200);
        // The phone page signs in with ?k= and sets the cookie.
        let phone = ureq::get(&format!("{base}/phone?k=TESTKEY234")).call().unwrap();
        assert!(phone.header("Set-Cookie").unwrap().contains("HttpOnly"));
        // Sharing turned off: nothing answers.
        hub.on.store(false, Ordering::SeqCst);
        assert!(matches!(ureq::get(&format!("{base}/api/info")).set(KEY_HEADER, "TESTKEY234").call(), Err(ureq::Error::Status(503, _))));
        server.unblock();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wrong_keys_get_an_address_locked_out() {
        let (hub, server, addr, dir) = start_test_hub("lockout");
        let base = format!("http://{addr}");
        let f = dir.join("ok.bin");
        std::fs::write(&f, b"fine").unwrap();
        let good = hub.links.lock().unwrap().create(&f, 3600, links::now_secs(), None).unwrap();
        let dead = |n: u32| {
            for _ in 0..n {
                let _ = ureq::get(&format!("{base}/s/0123456789abcdef0123456789abcdef")).call();
            }
        };
        // Hunt B S7: a few dead or mistyped links (an expired link opened
        // again and again) lock nothing: valid links and the key still work.
        dead(crate::share::MAX_FAILS * 2);
        assert_eq!(ureq::get(&format!("{base}/s/{}/file", good.token)).call().unwrap().status(), 200);
        assert_eq!(ureq::get(&format!("{base}/api/info")).set(KEY_HEADER, "TESTKEY234").call().unwrap().status(), 200);
        // A scan of tokens locks the links, but not the key routes.
        dead(crate::share::MAX_LINK_MISSES);
        assert!(matches!(ureq::get(&format!("{base}/s/{}/file", good.token)).call(), Err(ureq::Error::Status(429, _))));
        assert_eq!(ureq::get(&format!("{base}/api/info")).set(KEY_HEADER, "TESTKEY234").call().unwrap().status(), 200);
        // Wrong keys lock everything, even the right key, for a while.
        for _ in 0..crate::share::MAX_FAILS {
            let _ = ureq::get(&format!("{base}/api/info")).set(KEY_HEADER, "WRONGKEY99").call();
        }
        assert!(matches!(ureq::get(&format!("{base}/api/info")).set(KEY_HEADER, "TESTKEY234").call(), Err(ureq::Error::Status(429, _))));
        server.unblock();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn phone_uploads_land_in_downloads_under_a_new_name() {
        let (hub, server, addr, dir) = start_test_hub("upload");
        let base = format!("http://{addr}");
        std::fs::create_dir_all(&hub.downloads).unwrap();
        std::fs::write(hub.downloads.join("photo.jpg"), b"already here").unwrap();
        let body = vec![42u8; 70_000];
        let r = ureq::put(&format!("{base}/api/upload?name=..%2F..%2Fphoto.jpg")).set(KEY_HEADER, "TESTKEY234").send_bytes(&body).unwrap();
        let v: Value = serde_json::from_str(&r.into_string().unwrap()).unwrap();
        assert_eq!(v["name"], "photo (2).jpg");
        assert_eq!(std::fs::read(hub.downloads.join("photo (2).jpg")).unwrap(), body);
        assert_eq!(std::fs::read(hub.downloads.join("photo.jpg")).unwrap(), b"already here", "never overwritten");
        // Nothing outside Downloads, and no leftovers.
        assert!(!dir.join("photo.jpg").exists());
        let names: Vec<String> = std::fs::read_dir(&hub.downloads).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
        // Uploading needs the header key (a cookie alone can't write).
        assert!(matches!(ureq::put(&format!("{base}/api/upload?name=x.txt")).set("Cookie", "trees_key=TESTKEY234").send_bytes(b"x"), Err(ureq::Error::Status(401, _))));
        server.unblock();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Raw HTTP: sends `head` (+ `body`), optionally keeps the connection
    /// open for `hold`, then reads the reply's status line.
    fn raw(addr: SocketAddr, head: &str, body: &[u8], hold: Duration) -> String {
        use std::io::Write;
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(head.as_bytes()).unwrap();
        let _ = s.write_all(body);
        std::thread::sleep(hold);
        let _ = s.shutdown(std::net::Shutdown::Write);
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        String::from_utf8_lossy(&out).lines().next().unwrap_or("").to_string()
    }

    fn leftovers(hub: &Hub) -> Vec<String> {
        std::fs::read_dir(&hub.downloads).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default()
    }

    /// Hunt B S1: tiny_http aborted the process here (it allocated the whole
    /// claimed body to throw it away). Every early answer is checked.
    #[test]
    fn a_huge_content_length_never_takes_trees_down() {
        let (hub, server, addr, dir) = start_test_hub("huge");
        let link_less = "/s/0123456789abcdef0123456789abcdef";
        for (route, want) in [("GET /api/info", "401"), (&*format!("GET {link_less}"), "404"), ("PUT /api/upload?name=x.bin", "507"), ("POST /api/offer", "401"), ("POST /api/pair/hello", "400")] {
            let key = if want == "507" { "X-Trees-Key: TESTKEY234\r\n" } else { "" };
            let r = raw(addr, &format!("{route} HTTP/1.1\r\nHost: x\r\n{key}Content-Length: 1000000000000000\r\n\r\n"), b"abc", Duration::ZERO);
            assert!(r.contains(want), "{route}: {r}");
        }
        // Locked out by wrong keys: 429, same body claim.
        for _ in 0..crate::share::MAX_FAILS {
            let _ = raw(addr, "GET /api/info HTTP/1.1\r\n\r\n", b"", Duration::ZERO);
        }
        let r = raw(addr, "GET /api/info HTTP/1.1\r\nContent-Length: 18446744073709551615\r\n\r\n", b"", Duration::ZERO);
        assert!(r.contains("429"), "{r}");
        // Still alive, nothing left behind, nothing held.
        *hub.guard.lock().unwrap() = Default::default();
        assert_eq!(ureq::get(&format!("http://{addr}/api/info")).set(KEY_HEADER, "TESTKEY234").call().unwrap().status(), 200);
        assert!(leftovers(&hub).is_empty(), "{:?}", leftovers(&hub));
        assert_eq!(*hub.reserved.lock().unwrap(), 0);
        server.unblock();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Hunt B S2: a phone that stops halfway (cancel, screen lock, Wi-Fi).
    #[test]
    fn a_cut_off_upload_leaves_no_part_file() {
        let (hub, server, addr, dir) = start_test_hub("cutoff");
        let r = raw(addr, "PUT /api/upload?name=clip.mp4 HTTP/1.1\r\nX-Trees-Key: TESTKEY234\r\nContent-Length: 10000000\r\n\r\n", &vec![7u8; 300_000], Duration::from_millis(200));
        assert!(r.contains("400"), "{r}");
        assert!(leftovers(&hub).is_empty(), "{:?}", leftovers(&hub));
        assert_eq!(*hub.reserved.lock().unwrap(), 0, "the space is given back");
        assert_eq!(ureq::get(&format!("http://{addr}/api/info")).set(KEY_HEADER, "TESTKEY234").call().unwrap().status(), 200);
        server.unblock();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Hunt B S2 + S3: too big for the drive gets 507 (and no crash); two
    /// uploads that each fit but not together: the second gets 507.
    #[test]
    fn uploads_running_together_share_the_free_space() {
        let (hub, server, addr, dir) = start_test_hub("race");
        const MB: u64 = 1 << 20;
        *hub.fake_free.lock().unwrap() = Some(crate::share::UPLOAD_RESERVE + 3 * MB);
        let head = |name: &str, len: u64| format!("PUT /api/upload?name={name} HTTP/1.1\r\nX-Trees-Key: TESTKEY234\r\nContent-Length: {len}\r\n\r\n");
        assert!(raw(addr, &head("big.bin", 4 * MB), b"x", Duration::ZERO).contains("507"));
        // A: 2 MB, held open after its first KB.
        let a = std::thread::spawn({
            let h = head("a.bin", 2 * MB);
            move || raw(addr, &h, &[1u8; 1024], Duration::from_millis(1500))
        });
        std::thread::sleep(Duration::from_millis(500));
        assert!(*hub.reserved.lock().unwrap() > MB, "A holds its space");
        assert!(raw(addr, &head("b.bin", 2 * MB), b"x", Duration::ZERO).contains("507"), "B doesn't fit next to A");
        assert!(a.join().unwrap().contains("400"), "A was cut off");
        assert_eq!(*hub.reserved.lock().unwrap(), 0);
        // With A gone, B fits.
        let body = vec![9u8; 2 * MB as usize];
        let r = ureq::put(&format!("http://{addr}/api/upload?name=b.bin")).set(KEY_HEADER, "TESTKEY234").send_bytes(&body).unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(std::fs::read(hub.downloads.join("b.bin")).unwrap().len(), body.len());
        assert_eq!(leftovers(&hub), vec!["b.bin".to_string()]);
        server.unblock();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Hunt B S10: share links are for reading; several ranges get the whole file.
    #[test]
    fn share_links_only_read_and_multi_ranges_get_everything() {
        let (hub, server, addr, dir) = start_test_hub("methods");
        let f = dir.join("n.bin");
        let data: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        std::fs::write(&f, &data).unwrap();
        let link = hub.links.lock().unwrap().create(&f, 3600, links::now_secs(), None).unwrap();
        let url = format!("http://{addr}/s/{}/file", link.token);
        for m in ["POST", "PUT", "DELETE"] {
            match ureq::request(m, &url).call() {
                Err(ureq::Error::Status(405, r)) => assert_eq!(r.header("Allow"), Some("GET, HEAD")),
                other => panic!("{m} answered {:?}", other.map(|r| r.status())),
            }
        }
        assert_eq!(hub.links.lock().unwrap().links[0].downloads, 0, "nothing was served");
        let r = ureq::get(&url).set("Range", "bytes=0-1,4-6").call().unwrap();
        assert_eq!(r.status(), 200);
        let mut got = Vec::new();
        r.into_reader().read_to_end(&mut got).unwrap();
        assert_eq!(got, data);
        assert_eq!(ureq::get(&url).set("Range", "bytes=4-6").call().unwrap().status(), 206);
        server.unblock();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Hunt B S9: offers past the cap are refused, not answered "ok" and dropped.
    #[test]
    fn offers_past_the_cap_are_refused() {
        let (hub, server, addr, dir) = start_test_hub("offers");
        let post = |i: usize| {
            let t = format!("{:032x}", i + 1);
            let body = json!({"from": "Laptop", "name": format!("f{i}.bin"), "size": 1, "url": format!("http://127.0.0.1:47640/s/{t}/file")});
            match ureq::post(&format!("http://{addr}/api/offer")).set(KEY_HEADER, "TESTKEY234").send_string(&body.to_string()) {
                Ok(r) => r.status(),
                Err(ureq::Error::Status(c, _)) => c,
                Err(e) => panic!("{e}"),
            }
        };
        for i in 0..MAX_OFFERS {
            assert_eq!(post(i), 200, "offer {i}");
        }
        assert_eq!(post(MAX_OFFERS), 429);
        assert_eq!(hub.offers.lock().unwrap().len(), MAX_OFFERS);
        // The same link offered again replaces its waiting offer.
        assert_eq!(post(3), 200);
        assert_eq!(hub.offers.lock().unwrap().len(), MAX_OFFERS);
        server.unblock();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Hunt B S4: downloads say how big they are.
    #[test]
    fn downloads_have_a_content_length() {
        let (hub, server, addr, dir) = start_test_hub("length");
        let f = dir.join("big.bin");
        std::fs::write(&f, vec![3u8; 300_000]).unwrap();
        let link = hub.links.lock().unwrap().create(&f, 3600, links::now_secs(), None).unwrap();
        let r = ureq::get(&format!("http://{addr}/s/{}/file", link.token)).call().unwrap();
        assert_eq!(r.header("Content-Length"), Some("300000"));
        assert!(r.header("Transfer-Encoding").is_none());
        let h = ureq::head(&format!("http://{addr}/s/{}/file", link.token)).call().unwrap();
        assert_eq!(h.header("Content-Length"), Some("300000"));
        server.unblock();
        std::fs::remove_dir_all(&dir).ok();
    }
}
