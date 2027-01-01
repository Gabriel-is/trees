//! A small HTTP/1.1 server for the sharing routes, built on std only.
//!
//! Why not tiny_http: version 0.12 throws an unread request body away by
//! allocating a buffer of the whole remaining `Content-Length`, so one
//! request claiming a huge body aborts the process (out of memory), with no
//! key needed. It also starts a thread per connection with no limit and has
//! no header limits or timeouts. This server keeps everything a LAN client
//! can send bounded:
//! - a fixed number of worker threads and a short queue; past that, new
//!   connections get 503 and are closed;
//! - who may connect at all is decided before a byte is read, and one address
//!   only gets part of the workers;
//! - request line + headers capped in size and count, and read within a total
//!   time however slowly they drip in; so are small bodies;
//! - a body is only ever read by the route that wants it, in fixed-size
//!   chunks; whatever is left unread is drained only if it's small, otherwise
//!   the connection is closed after the reply;
//! - every reply has a `Content-Length` (downloads show size and progress).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Connections handled at the same time (downloads hold one each).
pub const WORKERS: usize = 24;
/// Of the connections being handled or waiting, at most this many from one
/// address, so one device can't take every worker (a browser opens six).
pub const PER_ADDR: usize = 10;
/// Accepted connections waiting for a worker.
pub const QUEUE: usize = 16;
/// Request line + headers, in bytes.
pub const MAX_HEAD: usize = 16 * 1024;
pub const MAX_HEADERS: usize = 64;
/// Unread body left after a reply that is still read and thrown away so the
/// connection can be reused; anything bigger closes the connection.
pub const DRAIN_MAX: u64 = 64 * 1024;
/// How long a client may keep a worker waiting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Times {
    /// The whole request head, from when the connection is ready for one.
    head: Duration,
    /// An unread rest of a body thrown away.
    drain: Duration,
    /// Nothing more of a body comes.
    body: Duration,
    /// Nothing more of a reply is taken.
    write: Duration,
}
const TIMES: Times = Times { head: Duration::from_secs(15), drain: Duration::from_secs(5), body: Duration::from_secs(60), write: Duration::from_secs(60) };
/// A whole small JSON body.
pub const SMALL_BODY_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Head,
    Post,
    Put,
    Other(String),
}

/// The reading half of a connection. Every read ends within `idle`, and all
/// of them together by `until`: a client sending a byte now and then can't
/// hold a worker.
struct Timed {
    conn: TcpStream,
    idle: Duration,
    until: Option<Instant>,
}

impl Timed {
    fn within(&mut self, total: Duration) {
        self.idle = total;
        self.until = Some(Instant::now() + total);
    }

    fn idle(&mut self, idle: Duration) {
        self.idle = idle;
        self.until = None;
    }
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut wait = self.idle;
        if let Some(until) = self.until {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "too slow"));
            }
            wait = wait.min(left);
        }
        // Zero would mean "wait forever" (and is refused).
        self.conn.set_read_timeout(Some(wait.max(Duration::from_millis(1))))?;
        self.conn.read(buf)
    }
}

pub struct Request<'a> {
    method: Method,
    url: String,
    headers: Vec<(String, String)>,
    remote: SocketAddr,
    /// The address this connection came in on (the server's own).
    local: SocketAddr,
    body_len: Option<u64>,
    /// Body bytes not read yet.
    left: u64,
    expects_continue: bool,
    reader: &'a mut BufReader<Timed>,
    writer: &'a TcpStream,
}

impl<'a> Request<'a> {
    pub fn method(&self) -> &Method {
        &self.method
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.remote
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// The `Content-Length` the client claimed (nothing has been read).
    pub fn body_length(&self) -> Option<u64> {
        self.body_len
    }

    /// Reads up to `buf.len()` body bytes; 0 at the end of the body. Sends
    /// `100 Continue` first if the client asked for it.
    pub fn read_body(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        if self.expects_continue {
            self.expects_continue = false;
            let mut w = self.writer;
            w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            w.flush()?;
        }
        let max = buf.len().min(self.left.min(usize::MAX as u64) as usize);
        let n = self.reader.read(&mut buf[..max])?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the body was cut off"));
        }
        self.left -= n as u64;
        Ok(n)
    }

    /// The rest of the body must arrive within `total`.
    pub fn body_within(&mut self, total: Duration) {
        self.reader.get_mut().within(total);
    }

    /// The body as a reader (at most `Content-Length` bytes).
    pub fn body(&mut self) -> BodyReader<'_, 'a> {
        BodyReader(self)
    }
}

pub struct BodyReader<'r, 'a>(&'r mut Request<'a>);

impl Read for BodyReader<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read_body(buf)
    }
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Read + Send>,
    pub len: u64,
}

impl Response {
    pub fn new(status: u16, body: Vec<u8>) -> Response {
        let len = body.len() as u64;
        Response { status, headers: Vec::new(), body: Box::new(std::io::Cursor::new(body)), len }
    }

    /// A streamed body of exactly `len` bytes.
    pub fn stream(status: u16, body: Box<dyn Read + Send>, len: u64) -> Response {
        Response { status, headers: Vec::new(), body, len }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Response {
        // Header values from us never carry line breaks.
        let clean = |s: &str| s.chars().filter(|c| *c != '\r' && *c != '\n').collect::<String>();
        self.headers.push((clean(name), clean(value)));
        self
    }
}

pub type Handler = dyn Fn(&mut Request<'_>) -> Response + Send + Sync;
/// Whether a device may connect: (its address, ours).
pub type Admit = dyn Fn(IpAddr, IpAddr) -> bool + Send + Sync;

type PerAddr = Arc<Mutex<HashMap<IpAddr, usize>>>;

/// An accepted connection, counted for its address until it's closed.
struct Conn {
    stream: TcpStream,
    key: IpAddr,
    open: PerAddr,
}

impl Conn {
    /// Counts `stream`; given back if its address has `PER_ADDR` already.
    fn count(stream: TcpStream, ip: IpAddr, open: &PerAddr) -> Result<Conn, TcpStream> {
        let key = super::strike_key(ip);
        let Ok(mut map) = open.lock() else { return Err(stream) };
        let n = map.entry(key).or_insert(0);
        if *n >= PER_ADDR {
            return Err(stream);
        }
        *n += 1;
        Ok(Conn { stream, key, open: open.clone() })
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Ok(mut map) = self.open.lock() {
            if let Some(n) = map.get_mut(&self.key) {
                *n -= 1;
                if *n == 0 {
                    map.remove(&self.key);
                }
            }
        }
    }
}

/// A running server; `unblock` stops it taking new connections.
pub struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Server {
    pub fn server_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn unblock(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.unblock();
    }
}

pub fn serve(addr: SocketAddr, admit: Arc<Admit>, handler: Arc<Handler>) -> std::io::Result<Arc<Server>> {
    serve_with(addr, admit, handler, WORKERS, QUEUE, TIMES)
}

pub fn serve_with(addr: SocketAddr, admit: Arc<Admit>, handler: Arc<Handler>, workers: usize, queue: usize, times: Times) -> std::io::Result<Arc<Server>> {
    let listener = TcpListener::bind(addr)?;
    // The accept loop looks every `ACCEPT_EVERY` whether it should stop. (It
    // can't be woken by connecting to it once the network address is gone.)
    listener.set_nonblocking(true)?;
    let bound = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = sync_channel::<Conn>(queue);
    let rx = Arc::new(Mutex::new(rx));
    for i in 0..workers.max(1) {
        let rx = rx.clone();
        let handler = handler.clone();
        std::thread::Builder::new().name(format!("share-http-{i}")).spawn(move || worker(&rx, &*handler, times))?;
    }
    // Turned-away connections are answered on their own thread (one, with a
    // short queue) so the accept loop never waits on a slow client.
    let (busy_tx, busy_rx) = sync_channel::<TcpStream>(BUSY_QUEUE);
    std::thread::Builder::new().name("share-busy".into()).spawn(move || {
        while let Ok(conn) = busy_rx.recv() {
            busy(conn);
        }
    })?;
    let s = stop.clone();
    let open = PerAddr::default();
    std::thread::Builder::new().name("share-server".into()).spawn(move || {
        while !s.load(Ordering::SeqCst) {
            let Ok((conn, _)) = listener.accept() else {
                // Nobody there, or out of handles or similar.
                std::thread::sleep(ACCEPT_EVERY);
                continue;
            };
            // On Windows it takes after the listener.
            if conn.set_nonblocking(false).is_err() {
                continue;
            }
            let (Ok(peer), Ok(local)) = (conn.peer_addr(), conn.local_addr()) else { continue };
            // Not from here: closed without reading anything.
            if !admit(peer.ip(), local.ip()) {
                continue;
            }
            let conn = match Conn::count(conn, peer.ip(), &open) {
                Ok(c) => c,
                Err(conn) => {
                    drop(busy_tx.try_send(conn));
                    continue;
                }
            };
            match tx.try_send(conn) {
                Ok(()) => {}
                // Past even that: just close.
                Err(TrySendError::Full(conn)) => drop(conn.stream.try_clone().map(|c| busy_tx.try_send(c))),
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
        // Dropping `tx` ends the workers once they finish what they have.
    })?;
    Ok(Arc::new(Server { addr: bound, stop }))
}

const ACCEPT_EVERY: Duration = Duration::from_millis(40);

/// Turned-away connections waiting for their 503.
const BUSY_QUEUE: usize = 64;

/// Every worker is busy and the queue is full: say so and close. The
/// request is read (briefly, a little) before closing: closing a socket
/// with unread bytes sends a reset, and Windows then throws away the 503
/// before the client reads it.
fn busy(mut conn: TcpStream) {
    let _ = conn.set_write_timeout(Some(Duration::from_secs(1)));
    let body = br#"{"error":"busy, try again in a moment"}"#;
    let _ = write!(conn, "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nRetry-After: 2\r\nConnection: close\r\n\r\n", body.len());
    let _ = conn.write_all(body);
    let _ = conn.shutdown(Shutdown::Write);
    let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
    let until = Instant::now() + Duration::from_millis(400);
    let mut buf = [0u8; 4096];
    let mut total = 0usize;
    while Instant::now() < until && total < 64 * 1024 {
        match conn.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => total += n,
        }
    }
}

fn worker(rx: &Mutex<Receiver<Conn>>, handler: &Handler, times: Times) {
    loop {
        let conn = {
            let Ok(rx) = rx.lock() else { return };
            match rx.recv() {
                Ok(c) => c,
                Err(_) => return,
            }
        };
        // A panic in one request must not take a worker away for good.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| connection(&conn.stream, handler, times)));
    }
}

enum Head {
    Ok { method: Method, url: String, headers: Vec<(String, String)>, close: bool },
    /// The client closed or went quiet between requests.
    Gone,
    Bad(u16, &'static str),
}

fn read_head(reader: &mut BufReader<Timed>) -> Head {
    let mut budget = MAX_HEAD;
    let mut lines: Vec<String> = Vec::new();
    loop {
        let mut line = Vec::new();
        let n = match (&mut *reader).take(budget as u64).read_until(b'\n', &mut line) {
            Ok(n) => n,
            Err(_) if lines.is_empty() => return Head::Gone,
            Err(_) => return Head::Bad(408, "Request Timeout"),
        };
        if n == 0 {
            return if lines.is_empty() { Head::Gone } else { Head::Bad(400, "Bad Request") };
        }
        if !line.ends_with(b"\n") {
            // Out of budget mid-line.
            return Head::Bad(431, "Request Header Fields Too Large");
        }
        budget -= n;
        let text = String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']).to_string();
        if text.is_empty() {
            if lines.is_empty() {
                // Stray blank lines before a request are allowed.
                continue;
            }
            break;
        }
        lines.push(text);
        if lines.len() > MAX_HEADERS + 1 {
            return Head::Bad(431, "Request Header Fields Too Large");
        }
    }
    let mut parts = lines[0].split(' ');
    let (Some(m), Some(url), Some(ver), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Head::Bad(400, "Bad Request");
    };
    if !url.starts_with('/') {
        return Head::Bad(400, "Bad Request");
    }
    let http10 = match ver {
        "HTTP/1.1" => false,
        "HTTP/1.0" => true,
        _ => return Head::Bad(505, "HTTP Version Not Supported"),
    };
    let method = match m {
        "GET" => Method::Get,
        "HEAD" => Method::Head,
        "POST" => Method::Post,
        "PUT" => Method::Put,
        other if !other.is_empty() && other.bytes().all(|b| b.is_ascii_uppercase()) => Method::Other(other.to_string()),
        _ => return Head::Bad(400, "Bad Request"),
    };
    let mut headers = Vec::with_capacity(lines.len() - 1);
    for l in &lines[1..] {
        let Some((k, v)) = l.split_once(':') else { return Head::Bad(400, "Bad Request") };
        let k = k.trim();
        if k.is_empty() || k.contains(' ') {
            return Head::Bad(400, "Bad Request");
        }
        headers.push((k.to_string(), v.trim().to_string()));
    }
    let conn = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("Connection")).map(|(_, v)| v.to_ascii_lowercase());
    let close = match conn.as_deref() {
        Some(v) if v.contains("close") => true,
        Some(v) if v.contains("keep-alive") => false,
        _ => http10,
    };
    Head::Ok { method, url: url.to_string(), headers, close }
}

fn reason(code: u16) -> &'static str {
    match code {
        100 => "Continue",
        200 => "OK",
        206 => "Partial Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Content Too Large",
        416 => "Range Not Satisfiable",
        421 => "Misdirected Request",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        507 => "Insufficient Storage",
        _ => "Unknown",
    }
}

fn write_response(w: &mut impl Write, mut resp: Response, head_only: bool, close: bool) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason(resp.status));
    for (k, v) in &resp.headers {
        if ["content-length", "connection", "transfer-encoding"].iter().any(|x| k.eq_ignore_ascii_case(x)) {
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n", resp.len));
    if close {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes())?;
    if !head_only {
        let mut buf = vec![0u8; 256 * 1024];
        let mut left = resp.len;
        while left > 0 {
            let want = buf.len().min(left.min(usize::MAX as u64) as usize);
            let n = resp.body.read(&mut buf[..want])?;
            if n == 0 {
                // The file got shorter under us: the length already went out.
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "body ended early"));
            }
            w.write_all(&buf[..n])?;
            left -= n as u64;
        }
    }
    w.flush()
}

/// Reads and throws away up to `max` bytes, in a fixed buffer.
fn drain(reader: &mut impl Read, mut left: u64, max: u64) -> bool {
    if left > max {
        return false;
    }
    let mut buf = [0u8; 8192];
    while left > 0 {
        match reader.read(&mut buf[..(left.min(8192) as usize)]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => left -= n as u64,
        }
    }
    true
}

fn connection(conn: &TcpStream, handler: &Handler, times: Times) {
    let Ok(remote) = conn.peer_addr() else { return };
    let Ok(local) = conn.local_addr() else { return };
    let _ = conn.set_nodelay(true);
    let _ = conn.set_write_timeout(Some(times.write));
    let Ok(read_half) = conn.try_clone() else { return };
    let mut reader = BufReader::with_capacity(16 * 1024, Timed { conn: read_half, idle: times.head, until: None });
    let mut conn = conn;
    loop {
        reader.get_mut().within(times.head);
        let (method, url, headers, mut close) = match read_head(&mut reader) {
            Head::Ok { method, url, headers, close } => (method, url, headers, close),
            Head::Gone => return,
            Head::Bad(code, why) => {
                let _ = write_response(&mut conn, Response::new(code, why.as_bytes().to_vec()), false, true);
                linger_close(conn, &mut reader);
                return;
            }
        };
        // Only Content-Length bodies; a chunked body would need a decoder and
        // nothing here sends one.
        if headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("Transfer-Encoding")) {
            let _ = write_response(&mut conn, Response::new(411, b"send a Content-Length".to_vec()), false, true);
            linger_close(conn, &mut reader);
            return;
        }
        let mut lens = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("Content-Length")).map(|(_, v)| v.parse::<u64>());
        let body_len = match (lens.next(), lens.next()) {
            (None, _) => None,
            (Some(Ok(n)), None) => Some(n),
            _ => {
                let _ = write_response(&mut conn, Response::new(400, b"bad Content-Length".to_vec()), false, true);
                linger_close(conn, &mut reader);
                return;
            }
        };
        let expects_continue = headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("Expect") && v.eq_ignore_ascii_case("100-continue"));
        reader.get_mut().idle(times.body);
        let head_only = method == Method::Head;
        let mut req = Request { method, url, headers, remote, local, body_len, left: body_len.unwrap_or(0), expects_continue, reader: &mut reader, writer: conn };
        let resp = handler(&mut req);
        let left = req.left;
        // A body the client is still waiting to send (100-continue never
        // sent) is simply never sent; otherwise unread bytes must go before
        // the next request can be read.
        let skip_drain = req.expects_continue;
        drop(req);
        if left > 0 && !skip_drain && left > DRAIN_MAX {
            close = true;
        }
        if left > 0 && skip_drain {
            close = true;
        }
        if write_response(&mut conn, resp, head_only, close).is_err() {
            return;
        }
        if close {
            linger_close(conn, &mut reader);
            return;
        }
        reader.get_mut().within(times.drain);
        if left > 0 && !drain(&mut reader, left, DRAIN_MAX) {
            return;
        }
    }
}

/// Closes after a reply without resetting the connection: a client still
/// sending a body would otherwise get a reset and might never see the reply.
/// Reads (and throws away) for at most a couple of seconds or a few MB.
fn linger_close(conn: &TcpStream, reader: &mut BufReader<Timed>) {
    let _ = conn.shutdown(Shutdown::Write);
    reader.get_mut().idle(Duration::from_millis(500));
    let until = Instant::now() + Duration::from_secs(2);
    let mut buf = [0u8; 8192];
    let mut total = 0usize;
    while Instant::now() < until && total < 4 << 20 {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => total += n,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo_server(workers: usize, queue: usize) -> Arc<Server> {
        let h: Arc<Handler> = Arc::new(|req: &mut Request<'_>| {
            if req.url() == "/slow" {
                std::thread::sleep(Duration::from_millis(1500));
            }
            if req.url() == "/read" {
                let mut got = Vec::new();
                let _ = req.body().take(1 << 20).read_to_end(&mut got);
                return Response::new(200, got.len().to_string().into_bytes());
            }
            Response::new(401, b"no".to_vec())
        });
        serve_with("127.0.0.1:0".parse().unwrap(), Arc::new(|_, _| true), h, workers, queue, TIMES).unwrap()
    }

    /// Sends a byte every 20 ms until the other side closes or `limit`; how
    /// long that took.
    fn drip(addr: SocketAddr, start: &[u8], limit: Duration) -> Duration {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(start).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let t0 = Instant::now();
        let mut buf = [0u8; 256];
        while t0.elapsed() < limit {
            if s.write_all(b"a").is_err() {
                break;
            }
            match s.read(&mut buf) {
                Ok(0) => break,
                Err(e) if !matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
                _ => {}
            }
        }
        t0.elapsed()
    }

    #[test]
    fn the_limits_are_the_decided_ones() {
        let secs = Duration::from_secs;
        assert_eq!((WORKERS, PER_ADDR, QUEUE, BUSY_QUEUE), (24, 10, 16, 64));
        assert_eq!((MAX_HEAD, MAX_HEADERS, DRAIN_MAX), (16_384, 64, 65_536));
        assert_eq!(TIMES, Times { head: secs(15), drain: secs(5), body: secs(60), write: secs(60) });
        assert_eq!(SMALL_BODY_DEADLINE, secs(10));
    }

    /// Each of these would keep the only worker for good.
    #[test]
    fn a_client_that_stalls_gives_its_worker_back() {
        let soon = Duration::from_millis(400);
        let long = Duration::from_secs(600);
        let all = Times { head: long, drain: long, body: long, write: long };
        // Says more is coming and goes quiet; sends what nobody reads, a byte
        // at a time; never takes the reply.
        for (case, head, times) in [
            ("body", "PUT /read HTTP/1.1\r\nContent-Length: 10\r\n\r\n", Times { body: soon, drain: soon, ..all }),
            ("drain", "PUT /x HTTP/1.1\r\nContent-Length: 60000\r\n\r\n", Times { drain: soon, ..all }),
            ("write", "GET /big HTTP/1.1\r\n\r\n", Times { write: soon, ..all }),
        ] {
            let h: Arc<Handler> = Arc::new(|req: &mut Request<'_>| match req.url() {
                "/read" => {
                    let _ = req.body().read_to_end(&mut Vec::new());
                    Response::new(200, Vec::new())
                }
                "/big" => Response::new(200, vec![0; 64 << 20]),
                _ => Response::new(401, Vec::new()),
            });
            let server = serve_with("127.0.0.1:0".parse().unwrap(), Arc::new(|_, _| true), h, 1, 4, times).unwrap();
            let addr = server.server_addr();
            let stall = TcpStream::connect(addr).unwrap();
            (&stall).write_all(head.as_bytes()).unwrap();
            let (done, over) = std::sync::mpsc::channel::<()>();
            let dripping = (case == "drain").then(|| {
                let mut s = stall.try_clone().unwrap();
                std::thread::spawn(move || while over.recv_timeout(Duration::from_millis(20)).is_err_and(|e| e == std::sync::mpsc::RecvTimeoutError::Timeout) && s.write_all(b"a").is_ok() {})
            });
            std::thread::sleep(Duration::from_millis(100));
            let next = send(addr, b"GET /x HTTP/1.1\r\nConnection: close\r\n\r\n");
            assert!(next.starts_with("HTTP/1.1 401"), "{case}: the next one got {next:?}");
            drop((done, stall));
            dripping.map(|d| d.join().unwrap());
            server.unblock();
        }
    }

    #[test]
    fn a_dripping_client_runs_out_of_time() {
        // The reader itself: bytes keep coming, but never a whole line.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let client = std::thread::spawn(move || drip(addr, b"GET /x HTTP/1.1\r\nX-Slow: ", Duration::from_secs(20)));
        let (conn, _) = l.accept().unwrap();
        let mut r = BufReader::new(Timed { conn, idle: Duration::from_secs(5), until: None });
        r.get_mut().within(Duration::from_millis(600));
        let t0 = Instant::now();
        assert!(matches!(read_head(&mut r), Head::Bad(408, _)));
        assert!(t0.elapsed() >= Duration::from_millis(500) && t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        drop(r);
        assert!(client.join().unwrap() < Duration::from_secs(10));
    }

    #[test]
    fn slow_heads_and_bodies_give_their_worker_back() {
        let h: Arc<Handler> = Arc::new(|req: &mut Request<'_>| {
            req.body_within(Duration::from_millis(500));
            let mut got = Vec::new();
            let ok = req.body().read_to_end(&mut got).is_ok();
            Response::new(if ok { 200 } else { 408 }, Vec::new())
        });
        let server = serve_with("127.0.0.1:0".parse().unwrap(), Arc::new(|_, _| true), h, 1, 4, TIMES).unwrap();
        let addr = server.server_addr();
        // One worker: a slow body, then a slow head, then a normal request.
        let body = std::thread::spawn(move || drip(addr, b"POST /x HTTP/1.1\r\nContent-Length: 60000\r\n\r\n", Duration::from_secs(60)));
        std::thread::sleep(Duration::from_millis(200));
        let head = std::thread::spawn(move || drip(addr, b"GET /", Duration::from_secs(60)));
        std::thread::sleep(Duration::from_millis(200));
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
        s.write_all(b"GET /x HTTP/1.1\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        assert!(body.join().unwrap() < Duration::from_secs(15));
        assert!(head.join().unwrap() < TIMES.head + Duration::from_secs(15));
        server.unblock();
    }

    #[test]
    fn a_stopped_server_gives_its_port_back() {
        let server = echo_server(1, 1);
        let addr = server.server_addr();
        assert!(send(addr, b"GET /x HTTP/1.1\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 401"));
        server.unblock();
        let until = Instant::now() + Duration::from_secs(10);
        while TcpListener::bind(addr).is_err() {
            assert!(Instant::now() < until, "still taken");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn devices_from_elsewhere_are_closed_unread() {
        let h: Arc<Handler> = Arc::new(|_: &mut Request<'_>| panic!("never asked"));
        let server = serve_with("127.0.0.1:0".parse().unwrap(), Arc::new(|_, _| false), h, 1, 1, TIMES).unwrap();
        assert_eq!(send(server.server_addr(), b"GET /x HTTP/1.1\r\n\r\n"), "");
        server.unblock();
    }

    #[test]
    fn one_address_gets_only_its_share() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let open = PerAddr::default();
        let conn = || TcpStream::connect(addr).unwrap();
        let ip: IpAddr = "192.168.1.5".parse().unwrap();
        let mut held: Vec<Conn> = (0..PER_ADDR).map(|_| Conn::count(conn(), ip, &open).ok().unwrap()).collect();
        assert!(Conn::count(conn(), ip, &open).is_err());
        assert!(Conn::count(conn(), "192.168.1.6".parse().unwrap(), &open).is_ok());
        held.pop();
        held.push(Conn::count(conn(), ip, &open).ok().unwrap());
        drop(held);
        assert!(open.lock().unwrap().is_empty());
        const { assert!(PER_ADDR < WORKERS) };
    }

    fn send(addr: SocketAddr, raw: &[u8]) -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let _ = s.write_all(raw);
        let _ = s.shutdown(Shutdown::Write);
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn a_huge_content_length_is_answered_and_never_allocated() {
        let server = echo_server(2, 2);
        let addr = server.server_addr();
        for claim in ["1000000000000000", "18446744073709551615", "4294967296"] {
            let r = send(addr, format!("GET /x HTTP/1.1\r\nHost: x\r\nContent-Length: {claim}\r\n\r\n").as_bytes());
            assert!(r.starts_with("HTTP/1.1 401"), "{r}");
            assert!(r.contains("Connection: close"), "{r}");
        }
        // Still serving.
        assert!(send(addr, b"GET /x HTTP/1.1\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 401"));
        server.unblock();
    }

    #[test]
    fn heads_are_bounded_and_bad_input_gets_a_clean_error() {
        let server = echo_server(2, 2);
        let addr = server.server_addr();
        let big = format!("GET /x HTTP/1.1\r\nX-Big: {}\r\n\r\n", "a".repeat(MAX_HEAD));
        assert!(send(addr, big.as_bytes()).starts_with("HTTP/1.1 431"));
        let many: String = (0..MAX_HEADERS + 5).map(|i| format!("X-{i}: 1\r\n")).collect();
        assert!(send(addr, format!("GET /x HTTP/1.1\r\n{many}\r\n").as_bytes()).starts_with("HTTP/1.1 431"));
        assert!(send(addr, b"GARBAGE\r\n\r\n").starts_with("HTTP/1.1 400"));
        assert!(send(addr, b"GET /x HTTP/2.0\r\n\r\n").starts_with("HTTP/1.1 505"));
        assert!(send(addr, b"GET /x HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\n").starts_with("HTTP/1.1 400"));
        assert!(send(addr, b"GET /x HTTP/1.1\r\nContent-Length: -1\r\n\r\n").starts_with("HTTP/1.1 400"));
        assert!(send(addr, b"PUT /read HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n").starts_with("HTTP/1.1 411"));
        assert!(send(addr, b"\xff\xfe\x00 / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 400"));
        // A body cut short.
        let r = send(addr, b"PUT /read HTTP/1.1\r\nContent-Length: 100\r\n\r\nshort");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        server.unblock();
    }

    #[test]
    fn keep_alive_works_and_small_leftovers_are_drained() {
        let server = echo_server(2, 2);
        let addr = server.server_addr();
        // Two requests on one connection; the first leaves its 5-byte body unread.
        let r = send(addr, b"POST /x HTTP/1.1\r\nContent-Length: 5\r\n\r\nhelloPUT /read HTTP/1.1\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc");
        assert_eq!(r.matches("HTTP/1.1 ").count(), 2, "{r}");
        assert!(r.ends_with("\r\n\r\n3"), "{r}");
        server.unblock();
    }

    #[test]
    fn past_the_worker_cap_new_connections_get_503() {
        // One worker, a queue of one, three slow requests at once: whichever
        // arrives while both places are taken is turned away, and only it.
        let server = echo_server(1, 1);
        let addr = server.server_addr();
        let reqs: Vec<_> = (0..3)
            .map(|_| {
                let h = std::thread::spawn(move || send(addr, b"GET /slow HTTP/1.1\r\nConnection: close\r\n\r\n"));
                std::thread::sleep(Duration::from_millis(100));
                h
            })
            .collect();
        let got: Vec<String> = reqs.into_iter().map(|h| h.join().unwrap()).collect();
        let busy = got.iter().filter(|r| r.starts_with("HTTP/1.1 503")).count();
        let served = got.iter().filter(|r| r.starts_with("HTTP/1.1 401")).count();
        assert_eq!((busy, served), (1, 2), "{got:?}");
        server.unblock();
    }
}
