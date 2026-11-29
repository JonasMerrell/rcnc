//! The monitor's web server: a page and JSON, and file uploads. It has nothing that can move the machine,
//! load, start or stop a program or change a setting: it never sees the controller, only the live view the
//! monitor thread renders and the journals on disk. Every request but one only reads those. The one that
//! writes, `POST /api/uploads/<name>`, saves a new file into the upload folder ([`uploads`]) and tells the
//! window it came; opening it is done at the machine.
//!
//! **Never in the controller's way.** Each connection gets a thread of its own (at most
//! [`MAX_CONNECTIONS`]; more are closed at once), with read and write timeouts, so a client that stalls,
//! or never reads its answer, ties up only its own thread until the timeout. The live view is an
//! `Arc<String>` swapped by the monitor thread: a request takes the pointer and lets go of the lock before
//! it writes a byte to the network.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde_json::json;

use crate::uploads::{self, Folder, Uploaded};
use crate::{journal, report, toolpath};

pub const MAX_CONNECTIONS: usize = 32;
pub const IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEADER: usize = 16 << 10;
const PAGE: &str = include_str!("../assets/index.html");

/// Every route, for the method check. GET routes answer HEAD the same without the body. The one POST
/// only adds a file to the upload folder.
pub const ROUTES: &[(&str, &str)] = &[
    ("GET", "/"),
    ("GET", "/api/live"),
    ("GET", "/api/runs"),
    ("GET", "/api/runs/<id>"),
    ("GET", "/api/runs/<id>/toolpath"),
    ("GET", "/api/runs/<id>/journal"),
    ("GET", "/api/runs/<id>/program"),
    ("GET", "/api/uploads"),
    ("GET", "/api/uploads/<name>"),
    ("POST", "/api/uploads/<name>"),
];

/// The header an upload must carry. A page on another site can't add it without the browser asking this
/// server first (a CORS preflight, which is refused), so a page elsewhere can't upload with the cookie.
pub const UPLOAD_HEADER: &str = "X-Rcnc-Upload";

/// What the server reads: the live view and the token (both kept current by the monitor thread), and
/// the journals' folder.
pub struct Shared {
    pub live: Mutex<Arc<String>>,
    pub token: RwLock<String>,
    pub runs_dir: Option<PathBuf>,
    /// The upload folder (None: uploads are off).
    pub uploads: Option<Folder>,
    /// Uploads the window hasn't been told about yet.
    uploaded: Mutex<Vec<Uploaded>>,
    /// The last toolpaths built, by run.
    toolpaths: Mutex<Vec<(String, Arc<String>)>>,
    active: AtomicUsize,
}

impl Shared {
    pub fn new(token: &str, runs_dir: Option<PathBuf>, uploads: Option<PathBuf>) -> Arc<Shared> {
        Arc::new(Shared {
            live: Mutex::new(Arc::new("{}".into())),
            token: RwLock::new(token.into()),
            runs_dir,
            uploads: uploads.map(Folder::new),
            uploaded: Mutex::new(vec![]),
            toolpaths: Mutex::new(vec![]),
            active: AtomicUsize::new(0),
        })
    }

    pub fn set_live(&self, json: String) {
        let json = Arc::new(json);
        match self.live.lock() {
            Ok(mut l) => *l = json,
            Err(p) => *p.into_inner() = json,
        }
    }

    fn live(&self) -> Arc<String> {
        match self.live.lock() {
            Ok(l) => l.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    pub fn set_token(&self, token: &str) {
        if let Ok(mut t) = self.token.write() {
            if *t != token {
                *t = token.into();
            }
        }
    }

    pub fn connections(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    /// The uploads since the last call (for the window, which shows them to open).
    pub fn take_uploaded(&self) -> Vec<Uploaded> {
        match self.uploaded.try_lock() {
            Ok(mut u) => std::mem::take(&mut *u),
            Err(_) => vec![],
        }
    }
}

/// Serve on `listener` on a thread of its own.
pub fn spawn(listener: TcpListener, shared: Arc<Shared>) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("monitor-http".into()).spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            if shared.active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                // busy (or someone holding connections open): close it rather than queue it
                drop(stream);
                continue;
            }
            shared.active.fetch_add(1, Ordering::SeqCst);
            let s = shared.clone();
            let spawned = std::thread::Builder::new().name("monitor-conn".into()).spawn(move || {
                struct Done(Arc<Shared>);
                impl Drop for Done {
                    fn drop(&mut self) {
                        self.0.active.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                let _done = Done(s.clone());
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_nodelay(true);
                let _ = handle(stream, &s);
            });
            if spawned.is_err() {
                shared.active.fetch_sub(1, Ordering::SeqCst);
            }
        }
    })
}

pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    /// Who sent it: the client's address, and the one a proxy says it forwarded for.
    pub peer: String,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// The request line and headers (at most [`MAX_HEADER`] bytes of them); the body, if any, is left in
/// `reader`.
fn read_request<R: BufRead>(reader: &mut R, peer: String) -> std::io::Result<Request> {
    let mut left = MAX_HEADER as u64;
    let mut read_line = |out: &mut String| -> std::io::Result<usize> {
        let n = reader.by_ref().take(left).read_line(out)?;
        left -= n as u64;
        Ok(n)
    };
    let mut line = String::new();
    read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut headers = vec![];
    loop {
        let mut h = String::new();
        if read_line(&mut h)? == 0 {
            break;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let mut req = Request { method, path, query, headers, peer };
    if let Some(f) = req.header("X-Forwarded-For").map(|f| f.chars().filter(|c| !c.is_control()).take(100).collect::<String>()) {
        req.peer = format!("{} (for {f})", req.peer);
    }
    Ok(req)
}

pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Body,
    pub extra: Vec<(&'static str, String)>,
}

pub enum Body {
    Text(String),
    Shared(Arc<String>),
    Static(&'static str),
    Bytes(Vec<u8>),
}

impl Body {
    fn bytes(&self) -> &[u8] {
        match self {
            Body::Text(s) => s.as_bytes(),
            Body::Shared(s) => s.as_bytes(),
            Body::Static(s) => s.as_bytes(),
            Body::Bytes(b) => b,
        }
    }
}

fn text(status: u16, msg: &str) -> Response {
    Response { status, content_type: "text/plain; charset=utf-8", body: Body::Text(format!("{msg}\n")), extra: vec![] }
}

fn json_body(v: serde_json::Value) -> Response {
    Response { status: 200, content_type: "application/json", body: Body::Text(v.to_string()), extra: vec![] }
}

fn handle(stream: TcpStream, shared: &Shared) -> std::io::Result<()> {
    let peer = stream.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
    let mut reader = BufReader::new(&stream);
    let req = read_request(&mut reader, peer)?;
    // curl and others wait for a go-ahead before sending a big body
    if is_upload(&req) && req.header("Expect").is_some_and(|e| e.eq_ignore_ascii_case("100-continue")) && upload_check(&req, shared).is_ok() {
        (&stream).write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let resp = answer(&req, shared, &mut reader);
    write_response(&stream, &req, resp)
}

/// The answer to one request, `body` what follows its headers (read only by an upload).
pub fn answer(req: &Request, shared: &Shared, body: &mut dyn Read) -> Response {
    if is_upload(req) {
        upload(req, shared, body)
    } else {
        respond(req, shared)
    }
}

fn write_response(mut stream: &TcpStream, req: &Request, resp: Response) -> std::io::Result<()> {
    let reason = match resp.status {
        200 => "OK",
        201 => "Created",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Content Too Large",
        507 => "Insufficient Storage",
        _ => "Error",
    };
    let body = resp.body.bytes();
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'\r\nConnection: close\r\n",
        resp.status,
        resp.content_type,
        body.len()
    );
    for (k, v) in &resp.extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if req.method != "HEAD" {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn is_upload(req: &Request) -> bool {
    req.method == "POST" && req.path.starts_with("/api/uploads/")
}

/// Whether an upload may be read in, from its headers alone: on, signed in, the header, a length.
fn upload_check(req: &Request, shared: &Shared) -> Result<(String, u64), Response> {
    let Some(folder) = &shared.uploads else { return Err(text(403, "uploads are off (rcnc Settings: Remote monitor)")) };
    let token = shared.token.read().map(|t| t.clone()).unwrap_or_default();
    if !matches!(authorized(req, &token), Auth::Yes) {
        return Err(unauthorized());
    }
    if req.header(UPLOAD_HEADER) != Some("1") {
        return Err(text(403, &format!("an upload needs the header {UPLOAD_HEADER}: 1")));
    }
    if req.header("Transfer-Encoding").is_some() {
        return Err(text(411, "send the file with a Content-Length, not chunked"));
    }
    let Some(len) = req.header("Content-Length").and_then(|l| l.trim().parse::<u64>().ok()) else { return Err(text(411, "an upload needs a Content-Length")) };
    let name = path_decode(req.path.trim_start_matches("/api/uploads/"));
    folder.check(&name, len).map_err(|uploads::Refused(status, m)| text(status, &m))?;
    Ok((name, len))
}

/// `POST /api/uploads/<name>`, the body the file: save it as a new file in the upload folder.
pub fn upload(req: &Request, shared: &Shared, body: &mut dyn Read) -> Response {
    let (name, len) = match upload_check(req, shared) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(folder) = &shared.uploads else { return text(403, "uploads are off") };
    match folder.save(&name, len, body, &req.peer) {
        Ok(u) => {
            let r = json!({"ok": true, "name": u.name, "bytes": u.bytes, "message": format!("Saved {} on the mill PC. Open it in rcnc at the machine.", u.name)});
            if let Ok(mut q) = shared.uploaded.lock() {
                q.push(u);
                // the window takes them every frame; if it's gone, don't keep piling up
                let cut = q.len().saturating_sub(100);
                q.drain(..cut);
            }
            Response { status: 201, ..json_body(r) }
        }
        Err(uploads::Refused(status, m)) => text(status, &m),
    }
}

fn unauthorized() -> Response {
    let mut r = text(401, "rcnc monitor: the password is the monitor token (any user name)");
    r.extra.push(("WWW-Authenticate", "Basic realm=\"rcnc monitor\", charset=\"UTF-8\"".into()));
    r
}

/// The answer to any request but an upload. Reads `shared`, the journals and the upload folder, changes
/// nothing.
pub fn respond(req: &Request, shared: &Shared) -> Response {
    if req.method != "GET" && req.method != "HEAD" {
        let upload_route = req.path.starts_with("/api/uploads/");
        let mut r = text(405, if upload_route { "uploads are POST; files are read with GET" } else { "this monitor has no way to change anything on the machine" });
        r.extra.push(("Allow", if upload_route { "GET, HEAD, POST" } else { "GET, HEAD" }.into()));
        return r;
    }
    let token = shared.token.read().map(|t| t.clone()).unwrap_or_default();
    match authorized(req, &token) {
        Auth::Yes => {}
        Auth::FromQuery => {
            // keep it in a cookie and take it out of the address bar (and the browser history)
            let mut r = text(302, "signed in");
            r.extra.push(("Location", req.path.clone()));
            r.extra.push(("Set-Cookie", format!("rcnc_monitor={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age=31536000")));
            return r;
        }
        Auth::No => return unauthorized(),
    }
    let path = req.path.trim_end_matches('/');
    match path {
        "" | "/index.html" => Response { status: 200, content_type: "text/html; charset=utf-8", body: Body::Static(PAGE), extra: vec![] },
        "/api/live" => Response { status: 200, content_type: "application/json", body: Body::Shared(shared.live()), extra: vec![] },
        "/api/runs" => match &shared.runs_dir {
            Some(d) => json_body(json!({"runs": report::list(d)})),
            None => json_body(json!({"runs": [], "note": "the run journal is off (machine.json monitor.journal)"})),
        },
        "/api/uploads" => match &shared.uploads {
            Some(f) => json_body(json!({
                "enabled": true,
                "files": f.list(),
                "folder": f.dir.display().to_string(),
                "max_bytes": uploads::MAX_FILE,
                "extensions": uploads::EXTENSIONS,
                "header": UPLOAD_HEADER,
            })),
            None => json_body(json!({"enabled": false, "files": [], "note": "uploads are off (rcnc Settings: Remote monitor)"})),
        },
        _ => {
            if let Some(rest) = path.strip_prefix("/api/runs/") {
                run_route(rest, shared)
            } else if let Some(name) = path.strip_prefix("/api/uploads/") {
                match shared.uploads.as_ref().and_then(|f| f.file(&path_decode(name))) {
                    Some(p) => match std::fs::read(&p) {
                        Ok(b) => {
                            let file = p.file_name().map(|n| n.to_string_lossy().replace(['"', '\\'], "_")).unwrap_or_default();
                            Response { status: 200, content_type: "application/octet-stream", body: Body::Bytes(b), extra: vec![("Content-Disposition", format!("attachment; filename=\"{file}\""))] }
                        }
                        Err(e) => text(500, &e.to_string()),
                    },
                    None => text(404, "no such upload"),
                }
            } else {
                text(404, "not found")
            }
        }
    }
}

fn run_route(rest: &str, shared: &Shared) -> Response {
    let Some(dir) = &shared.runs_dir else { return text(404, "the run journal is off") };
    let (id, what) = match rest.split_once('/') {
        Some((id, w)) => (id, w),
        None => (rest, ""),
    };
    if !journal::safe_name(id) || !dir.join(format!("{id}.jsonl")).is_file() {
        return text(404, "no such run");
    }
    match what {
        "" => match report::report(dir, id) {
            Ok(v) => json_body(v),
            Err(e) => text(500, &format!("can't read it: {e}")),
        },
        "journal" => match std::fs::read(dir.join(format!("{id}.jsonl"))) {
            Ok(b) => Response { status: 200, content_type: "application/x-ndjson; charset=utf-8", body: Body::Bytes(b), extra: vec![("Content-Disposition", format!("inline; filename=\"{id}.jsonl\""))] },
            Err(e) => text(500, &e.to_string()),
        },
        "program" => match std::fs::read(dir.join(format!("{id}.nc"))) {
            Ok(b) => Response { status: 200, content_type: "text/plain; charset=utf-8", body: Body::Bytes(b), extra: vec![] },
            Err(_) => text(404, "no copy of the program was kept for this run"),
        },
        "toolpath" => {
            let cached = shared.toolpaths.lock().ok().and_then(|c| c.iter().find(|(k, _)| k == id).map(|(_, v)| v.clone()));
            if let Some(v) = cached {
                return Response { status: 200, content_type: "application/json", body: Body::Shared(v), extra: vec![] };
            }
            let Ok(program) = std::fs::read_to_string(dir.join(format!("{id}.nc"))) else { return text(404, "no copy of the program was kept for this run") };
            let start = journal::read(&dir.join(format!("{id}.jsonl"))).ok().and_then(|r| r.records.into_iter().find(|r| r["ev"] == "run_start")).unwrap_or_default();
            let v = Arc::new(toolpath::build(&program, &start).to_string());
            if let Ok(mut c) = shared.toolpaths.lock() {
                c.retain(|(k, _)| k != id);
                c.push((id.to_string(), v.clone()));
                if c.len() > 3 {
                    c.remove(0);
                }
            }
            Response { status: 200, content_type: "application/json", body: Body::Shared(v), extra: vec![] }
        }
        _ => text(404, "not found"),
    }
}

enum Auth {
    Yes,
    /// Right token in `?token=`: answer with a cookie.
    FromQuery,
    No,
}

fn authorized(req: &Request, token: &str) -> Auth {
    // no token set: nobody gets in (the server doesn't start without one, this is belt and braces)
    if token.len() < crate::MIN_TOKEN {
        return Auth::No;
    }
    if let Some(a) = req.header("Authorization") {
        if let Some(b) = a.strip_prefix("Bearer ") {
            if same(b.trim(), token) {
                return Auth::Yes;
            }
        }
        if let Some(b) = a.strip_prefix("Basic ") {
            if let Some(dec) = base64_decode(b.trim()) {
                let dec = String::from_utf8_lossy(&dec);
                if let Some((_, pass)) = dec.split_once(':') {
                    if same(pass, token) {
                        return Auth::Yes;
                    }
                }
            }
        }
    }
    if let Some(c) = req.header("Cookie") {
        for part in c.split(';') {
            if let Some(v) = part.trim().strip_prefix("rcnc_monitor=") {
                if same(v, token) {
                    return Auth::Yes;
                }
            }
        }
    }
    for kv in req.query.split('&') {
        if let Some(v) = kv.strip_prefix("token=") {
            if same(&percent_decode(v), token) {
                return Auth::FromQuery;
            }
        }
    }
    Auth::No
}

/// Compare without stopping at the first difference.
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn percent_decode(s: &str) -> String {
    decode(s, true)
}

/// A path segment: `+` is a plus there.
fn path_decode(s: &str) -> String {
    decode(s, false)
}

fn decode(s: &str, plus_is_space: bool) -> String {
    let b = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' if plus_is_space => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32)
    };
    let s = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for &c in s {
        acc = (acc << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(method: &str, path: &str, auth: Option<&str>) -> Request {
        let (path, query) = match path.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (path.to_string(), String::new()),
        };
        Request {
            method: method.into(),
            path,
            query,
            headers: auth.map(|a| vec![("Authorization".to_string(), a.to_string())]).unwrap_or_default(),
            peer: "test".into(),
        }
    }

    fn respond(r: &Request, s: &Shared) -> Response {
        answer(r, s, &mut std::io::empty())
    }

    fn upload_req(name: &str, body: &[u8], auth: Option<&str>, header: bool) -> Request {
        let mut r = req("POST", &format!("/api/uploads/{name}"), auth);
        r.headers.push(("Content-Length".into(), body.len().to_string()));
        if header {
            r.headers.push((UPLOAD_HEADER.into(), "1".into()));
        }
        r
    }

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rcnc-srv-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    const TOKEN: &str = "abcdefghijkl1234";

    #[test]
    fn base64() {
        assert_eq!(base64_decode("dTphYmNkZWZnaGlqa2wxMjM0").unwrap(), b"u:abcdefghijkl1234");
        assert_eq!(base64_decode("YQ==").unwrap(), b"a");
        assert!(base64_decode("!!").is_none());
    }

    #[test]
    fn the_only_write_is_an_upload_and_anything_else_is_refused() {
        // every route reads, but the one upload
        let writes: Vec<_> = ROUTES.iter().filter(|(m, _)| *m != "GET").collect();
        assert_eq!(writes, [&("POST", "/api/uploads/<name>")]);
        let dir = temp("methods");
        let s = Shared::new(TOKEN, None, Some(dir.clone()));
        let bearer = format!("Bearer {TOKEN}");
        for (_, route) in ROUTES {
            let path = route.replace("<id>", "x").replace("<name>", "x.nc");
            for m in ["POST", "PUT", "DELETE", "PATCH", "OPTIONS", "CONNECT", "TRACE", "FOO"] {
                if m == "POST" && path.starts_with("/api/uploads/") {
                    continue;
                }
                // refused before the token is even looked at
                for auth in [None, Some(bearer.as_str())] {
                    let r = respond(&req(m, &path, auth), &s);
                    assert_eq!(r.status, 405, "{m} {path}");
                    assert!(r.extra.iter().any(|(k, v)| *k == "Allow" && v.starts_with("GET, HEAD")));
                }
            }
        }
        // none of those wrote anything
        assert!(!dir.exists());
        assert_eq!(respond(&req("GET", "/", Some(&bearer)), &s).status, 200);
        assert_eq!(respond(&req("HEAD", "/api/live", Some(&bearer)), &s).status, 200);
    }

    #[test]
    fn the_token_is_needed() {
        let s = Shared::new(TOKEN, None, None);
        assert_eq!(respond(&req("GET", "/api/live", None), &s).status, 401);
        assert_eq!(respond(&req("GET", "/api/live", Some("Bearer wrong-token-xx")), &s).status, 401);
        assert_eq!(respond(&req("GET", "/api/live", Some(&format!("Bearer {TOKEN}"))), &s).status, 200);
        assert_eq!(respond(&req("GET", "/api/live", Some("Basic dTphYmNkZWZnaGlqa2wxMjM0")), &s).status, 200);
        let r = respond(&req("GET", &format!("/?token={TOKEN}"), None), &s);
        assert_eq!(r.status, 302);
        assert!(r.extra.iter().any(|(k, v)| *k == "Set-Cookie" && v.contains(TOKEN) && v.contains("HttpOnly")));
        let mut c = req("GET", "/api/live", None);
        c.headers.push(("Cookie".into(), format!("a=b; rcnc_monitor={TOKEN}")));
        assert_eq!(respond(&c, &s).status, 200);
        // too short a token opens nothing, even when it's given
        let short = Shared::new("short", None, None);
        assert_eq!(respond(&req("GET", "/api/live", Some("Bearer short")), &short).status, 401);
    }

    #[test]
    fn run_names_cannot_leave_the_folder() {
        let dir = std::env::temp_dir().join(format!("rcnc-srv-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("secret.jsonl"), "{}\n").unwrap();
        let s = Shared::new(TOKEN, Some(dir.join("runs")), Some(dir.join("uploads")));
        let bearer = format!("Bearer {TOKEN}");
        for p in ["/api/runs/../secret", "/api/runs/..%2Fsecret", "/api/runs/%2e%2e/secret/journal", "/api/runs/C:\\x"] {
            assert_eq!(respond(&req("GET", p, Some(&bearer)), &s).status, 404, "{p}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uploads_need_the_token_the_header_and_a_good_name() {
        let dir = temp("upload");
        let s = Shared::new(TOKEN, None, Some(dir.clone()));
        let bearer = format!("Bearer {TOKEN}");
        let body = b"G0 X0\nM30\n";
        let up = |r: Request| answer(&r, &s, &mut &body[..]);
        assert_eq!(up(upload_req("part.nc", body, None, true)).status, 401);
        assert_eq!(up(upload_req("part.nc", body, Some("Bearer wrong-token-xx"), true)).status, 401);
        // a token in the address isn't enough to write
        let mut q = upload_req("part.nc", body, None, true);
        q.query = format!("token={TOKEN}");
        assert_eq!(up(q).status, 401);
        // the cookie alone (what a page on another site could ride on) isn't either
        let mut c = upload_req("part.nc", body, None, false);
        c.headers.push(("Cookie".into(), format!("rcnc_monitor={TOKEN}")));
        assert_eq!(up(c).status, 403);
        let mut nolen = req("POST", "/api/uploads/part.nc", Some(&bearer));
        nolen.headers.push((UPLOAD_HEADER.into(), "1".into()));
        assert_eq!(up(nolen).status, 411);
        for bad in ["..%2Fx.nc", "%2E%2E%5Cx.nc", "x.exe", "CON.nc", ".hidden.nc", "a%00.nc"] {
            assert_eq!(up(upload_req(bad, body, Some(&bearer), true)).status, 400, "{bad}");
        }
        assert!(!dir.exists() || std::fs::read_dir(&dir).unwrap().next().is_none(), "nothing saved yet");
        let r = up(upload_req("my%20part+1.nc", body, Some(&bearer), true));
        assert_eq!(r.status, 201);
        assert_eq!(std::fs::read(dir.join("my part+1.nc")).unwrap(), body);
        assert_eq!(up(upload_req("my%20part+1.nc", body, Some(&bearer), true)).status, 201);
        assert!(dir.join("my part+1 (2).nc").is_file(), "a second one never replaces the first");
        let got = s.take_uploaded();
        assert_eq!(got.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(), ["my part+1.nc", "my part+1 (2).nc"]);
        assert!(got.iter().all(|u| u.is_gcode() && u.from == "test"));
        assert!(s.take_uploaded().is_empty());
        let list = respond(&req("GET", "/api/uploads", Some(&bearer)), &s);
        let v: serde_json::Value = serde_json::from_slice(list.body.bytes()).unwrap();
        assert_eq!(v["files"].as_array().unwrap().len(), 2);
        let file = respond(&req("GET", "/api/uploads/my%20part+1.nc", Some(&bearer)), &s);
        assert_eq!((file.status, file.body.bytes()), (200, &body[..]));
        assert_eq!(respond(&req("GET", "/api/uploads/..%2F..%2Fsecret.nc", Some(&bearer)), &s).status, 404);
        // uploads off: refused, and nothing is listed
        let off = Shared::new(TOKEN, None, None);
        assert_eq!(answer(&upload_req("part.nc", body, Some(&bearer), true), &off, &mut &body[..]).status, 403);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
