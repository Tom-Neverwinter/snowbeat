//! Sharing the music folder on the local network: WebDAV (browse, stream, and with a password add, move and delete
//! files: Windows "Map network drive", macOS "Connect to Server", phone file managers, Kodi, VLC) and a DLNA/UPnP
//! media server (TVs, consoles, VLC, BubbleUPnP). Plain std networking, one thread per connection.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;

#[derive(Clone, Debug)]
pub struct Config {
    pub root: PathBuf,
    pub port: u16,
    /// Others may add, move and delete files. Only honoured with a password.
    pub write: bool,
    /// Empty: anyone on the network can browse and play.
    pub password: String,
    /// What DLNA clients and the WebDAV pages call this server.
    pub name: String,
}

struct Ctx {
    cfg: Config,
    root: PathBuf,
    uuid: String,
    stop: AtomicBool,
    conns: AtomicUsize,
}

/// A running share; dropping it stops the server.
pub struct Share {
    ctx: Arc<Ctx>,
    port: u16,
}

impl Share {
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.ctx.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)), Duration::from_millis(300));
        if let Some(lan) = lan_ip() {
            announce(&self.ctx, lan, self.port, "ssdp:byebye");
        }
    }
}

const MAX_CONNS: usize = 32;

pub fn start(cfg: Config) -> io::Result<Share> {
    let root = fs::canonicalize(&cfg.root)?;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, cfg.port))?;
    let port = listener.local_addr()?.port();
    // stable across restarts so DLNA clients keep their bookmarks
    let h = cfg.name.bytes().chain(root.to_string_lossy().bytes()).fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    let uuid = format!("uuid:5b0e5a7e-{:04x}-4000-8000-{:012x}", (h >> 48) as u16, h & 0xFFFF_FFFF_FFFF);
    let ctx = Arc::new(Ctx { cfg, root, uuid, stop: AtomicBool::new(false), conns: AtomicUsize::new(0) });
    let c = Arc::clone(&ctx);
    std::thread::Builder::new().name("share".into()).spawn(move || accept_loop(c, listener))?;
    let c = Arc::clone(&ctx);
    std::thread::Builder::new().name("ssdp".into()).spawn(move || ssdp_loop(c, port))?;
    Ok(Share { ctx, port })
}

/// This machine's address on the local network (no packet is sent).
pub fn lan_ip() -> Option<Ipv4Addr> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

fn accept_loop(ctx: Arc<Ctx>, listener: TcpListener) {
    for s in listener.incoming() {
        if ctx.stop.load(Ordering::Relaxed) {
            break;
        }
        let Ok(s) = s else { continue };
        if ctx.conns.load(Ordering::Relaxed) >= MAX_CONNS {
            continue;
        }
        ctx.conns.fetch_add(1, Ordering::Relaxed);
        let c = Arc::clone(&ctx);
        let spawned = std::thread::Builder::new().name("share-conn".into()).spawn(move || {
            let _ = serve(&c, s);
            c.conns.fetch_sub(1, Ordering::Relaxed);
        });
        if spawned.is_err() {
            ctx.conns.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

struct Req {
    method: String,
    path: String,
    headers: HashMap<String, String>,
}

impl Req {
    fn h(&self, k: &str) -> Option<&str> {
        self.headers.get(k).map(|s| s.as_str())
    }
}

/// One line, at most 8 KB: anyone on the network can connect, before any password, and a line with no end
/// would otherwise grow until the app runs out of memory.
fn read_line(r: &mut BufReader<TcpStream>, line: &mut String) -> io::Result<usize> {
    const MAX: u64 = 8192;
    let n = r.by_ref().take(MAX).read_line(line)?;
    if n as u64 == MAX && !line.ends_with('\n') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
    }
    Ok(n)
}

fn read_req(r: &mut BufReader<TcpStream>) -> io::Result<Option<Req>> {
    let mut line = String::new();
    if read_line(r, &mut line)? == 0 {
        return Ok(None);
    }
    let mut it = line.split_whitespace();
    let (Some(method), Some(target)) = (it.next(), it.next()) else { return Ok(None) };
    let mut headers = HashMap::new();
    for _ in 0..100 {
        let mut h = String::new();
        if read_line(r, &mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let path = target.split('?').next().unwrap_or("/");
    // absolute-form targets (some clients send the full URL)
    let path = path.strip_prefix("http://").map_or(path, |p| &p[p.find('/').unwrap_or(p.len())..]);
    Ok(Some(Req { method: method.to_ascii_uppercase(), path: path.to_string(), headers }))
}

struct Resp<'a> {
    w: &'a mut TcpStream,
    head_only: bool,
}

impl Resp<'_> {
    fn send(&mut self, status: &str, headers: &[(&str, String)], body: &[u8]) -> io::Result<()> {
        let mut h = format!("HTTP/1.1 {status}\r\nServer: Snowbeat UPnP/1.0 DLNADOC/1.50\r\nContent-Length: {}\r\n", body.len());
        for (k, v) in headers {
            h.push_str(&format!("{k}: {v}\r\n"));
        }
        h.push_str("\r\n");
        self.w.write_all(h.as_bytes())?;
        if !self.head_only {
            self.w.write_all(body)?;
        }
        Ok(())
    }

    fn status(&mut self, status: &str) -> io::Result<()> {
        self.send(status, &[], b"")
    }
}

fn serve(ctx: &Ctx, s: TcpStream) -> io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(60)))?;
    // a client that stops reading holds a thread and one of MAX_CONNS; long enough for a TV on pause
    s.set_write_timeout(Some(Duration::from_secs(600)))?;
    let mut w = s.try_clone()?;
    let mut r = BufReader::new(s);
    while let Some(req) = read_req(&mut r)? {
        if ctx.stop.load(Ordering::Relaxed) {
            break;
        }
        let len: u64 = req.h("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let chunked = req.h("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
        let mut body = Body { r: &mut r, left: len, chunked, done: !chunked && len == 0 };
        let close = req.h("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let mut resp = Resp { w: &mut w, head_only: req.method == "HEAD" };
        handle(ctx, &req, &mut body, &mut resp)?;
        // whatever the handler didn't read, so the next request starts in the right place
        io::copy(&mut body, &mut io::sink())?;
        if close {
            break;
        }
    }
    Ok(())
}

/// A request body: Content-Length or chunked.
struct Body<'a> {
    r: &'a mut BufReader<TcpStream>,
    left: u64,
    chunked: bool,
    done: bool,
}

impl Read for Body<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        if self.chunked && self.left == 0 {
            let mut line = String::new();
            read_line(self.r, &mut line)?;
            if line.trim().is_empty() {
                line.clear();
                read_line(self.r, &mut line)?;
            }
            let size = u64::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
            if size == 0 {
                let mut t = String::new();
                while read_line(self.r, &mut t)? > 0 && !t.trim().is_empty() {
                    t.clear();
                }
                self.done = true;
                return Ok(0);
            }
            self.left = size;
        }
        let n = self.r.by_ref().take(self.left.min(out.len() as u64)).read(out)?;
        if n == 0 && !out.is_empty() {
            // the sender hung up partway: not the end, or half a song would replace a whole one
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= n as u64;
        if !self.chunked && self.left == 0 {
            self.done = true;
        }
        Ok(n)
    }
}

fn authorized(ctx: &Ctx, req: &Req) -> bool {
    if ctx.cfg.password.is_empty() {
        return true;
    }
    let Some(b64) = req.h("authorization").and_then(|a| a.strip_prefix("Basic ").or_else(|| a.strip_prefix("basic "))) else { return false };
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else { return false };
    let raw = String::from_utf8_lossy(&raw);
    // any user name
    raw.split_once(':').is_some_and(|(_, p)| p == ctx.cfg.password)
}

fn can_write(ctx: &Ctx) -> bool {
    ctx.cfg.write && !ctx.cfg.password.is_empty()
}

/// Whether a request is meant for this device, by its Host: an address, or a name on the home network. A web page can make
/// its own name point here (DNS rebinding) and read what the browser gets, but it can't change that name.
fn for_us(host: Option<&str>) -> bool {
    let Some(h) = host.map(str::trim) else { return true };
    let name = if h.starts_with('[') { return true } else { h.split(':').next().unwrap_or("").trim_end_matches('.').to_ascii_lowercase() };
    !name.contains('.') || name.parse::<Ipv4Addr>().is_ok() || [".local", ".lan", ".home", ".internal", ".home.arpa"].iter().any(|s| name.ends_with(s))
}

fn handle(ctx: &Ctx, req: &Req, body: &mut Body, resp: &mut Resp) -> io::Result<()> {
    if ctx.cfg.password.is_empty() && !for_us(req.h("host")) {
        return resp.status("403 Forbidden");
    }
    let p = req.path.as_str();
    // DLNA devices never send a password: the description and browse service stay open only without one
    if let Some(rest) = p.strip_prefix("/dlna/") {
        if !ctx.cfg.password.is_empty() {
            return resp.status("403 Forbidden");
        }
        return dlna(ctx, rest, req, body, resp);
    }
    if !authorized(ctx, req) {
        return resp.send("401 Unauthorized", &[("WWW-Authenticate", format!("Basic realm=\"{}\"", ctx.cfg.name))], b"");
    }
    let Some(rel) = rel_path(p) else { return resp.status("400 Bad Request") };
    let Some(full) = resolve(ctx, &rel) else { return resp.status("403 Forbidden") };
    let dav_allow = if can_write(ctx) { "OPTIONS, GET, HEAD, PROPFIND, PROPPATCH, PUT, MKCOL, DELETE, MOVE, COPY, LOCK, UNLOCK" } else { "OPTIONS, GET, HEAD, PROPFIND" };
    match req.method.as_str() {
        "OPTIONS" => resp.send("200 OK", &[("DAV", "1, 2".into()), ("Allow", dav_allow.into()), ("MS-Author-Via", "DAV".into())], b""),
        "GET" | "HEAD" if full.is_dir() => {
            let page = listing(ctx, &rel, &full);
            resp.send("200 OK", &[("Content-Type", "text/html; charset=utf-8".into())], page.as_bytes())
        }
        "GET" | "HEAD" => send_file(&full, req, resp),
        "PROPFIND" => {
            if !full.exists() {
                return resp.status("404 Not Found");
            }
            let depth1 = req.h("depth") != Some("0");
            let xml = propfind(&rel, &full, depth1);
            resp.send("207 Multi-Status", &[("Content-Type", "application/xml; charset=utf-8".into())], xml.as_bytes())
        }
        m if !can_write(ctx) && matches!(m, "PUT" | "MKCOL" | "DELETE" | "MOVE" | "COPY" | "PROPPATCH" | "LOCK" | "UNLOCK") => resp.status("403 Forbidden"),
        _ if rel.is_empty() && req.method != "LOCK" && req.method != "UNLOCK" && req.method != "PROPPATCH" => resp.status("403 Forbidden"),
        "PUT" => {
            if full.is_dir() {
                return resp.status("409 Conflict");
            }
            let existed = full.exists();
            // keeps the extension: Android only lets apps create files in Music/ that look like music
            // and its own for each upload: a retry of one that hangs mustn't write into the same file
            static UPLOADS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = UPLOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp = full.with_file_name(format!(".part{n}-{}", full.file_name().and_then(|n| n.to_str()).unwrap_or("upload")));
            let res = File::create(&tmp).and_then(|mut f| io::copy(body, &mut f)).and_then(|_| fs::rename(&tmp, &full));
            match res {
                Ok(()) => resp.status(if existed { "204 No Content" } else { "201 Created" }),
                Err(e) => {
                    let _ = fs::remove_file(&tmp);
                    resp.status(if e.kind() == io::ErrorKind::NotFound { "409 Conflict" } else { "507 Insufficient Storage" })
                }
            }
        }
        "MKCOL" => match fs::create_dir(&full) {
            Ok(()) => resp.status("201 Created"),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => resp.status("405 Method Not Allowed"),
            Err(_) => resp.status("409 Conflict"),
        },
        "DELETE" => {
            let r = if full.is_dir() { fs::remove_dir_all(&full) } else { fs::remove_file(&full) };
            resp.status(if r.is_ok() { "204 No Content" } else { "404 Not Found" })
        }
        "MOVE" | "COPY" => {
            let Some(dest) = req.h("destination").and_then(rel_path).and_then(|d| resolve(ctx, &d).filter(|_| !d.is_empty())) else {
                return resp.status("400 Bad Request");
            };
            let Ok(src) = fs::canonicalize(&full) else { return resp.status("404 Not Found") };
            // storage that ignores case sees `Beatles` as `beatles` already there: deleting it would delete the source
            let same = fs::canonicalize(&dest).is_ok_and(|d| d == src);
            let inside = !same
                && dest.ancestors().find(|a| a.exists()).and_then(|a| fs::canonicalize(a).ok()).is_some_and(|a| a.starts_with(&src));
            // a folder moved over the one it's in: replacing that would delete it
            let around = !same && fs::canonicalize(&dest).is_ok_and(|d| src.starts_with(d));
            if inside || around || (same && req.method == "COPY") {
                return resp.status("409 Conflict");
            }
            let existed = dest.exists() && !same;
            if existed && req.h("overwrite") == Some("F") {
                return resp.status("412 Precondition Failed");
            }
            let remove = |p: &Path| if p.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) };
            // what's there is put aside until the new one is complete: a full disk must not cost it
            let aside = existed.then(|| dest.with_file_name(format!(".part-old-{}", dest.file_name().unwrap_or_default().to_string_lossy())));
            if let Some(a) = &aside {
                let _ = remove(a);
                if fs::rename(&dest, a).is_err() {
                    return resp.status("409 Conflict");
                }
            }
            let r = if req.method == "MOVE" { fs::rename(&full, &dest) } else { copy_tree(&full, &dest) };
            if r.is_err() && !same && req.method == "COPY" {
                let _ = remove(&dest);
            }
            if let Some(a) = &aside {
                let _ = if r.is_ok() { remove(a) } else { fs::rename(a, &dest) };
            }
            match r {
                Ok(()) => resp.status(if existed { "204 No Content" } else { "201 Created" }),
                Err(_) => resp.status("409 Conflict"),
            }
        }
        // Windows and macOS only mount writable with locking; a shared lock that's always granted is enough here
        "LOCK" => {
            let token = format!("opaquelocktoken:{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos());
            let xml = format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:prop xmlns:D=\"DAV:\"><D:lockdiscovery><D:activelock><D:locktype><D:write/></D:locktype><D:lockscope><D:exclusive/></D:lockscope><D:depth>0</D:depth><D:timeout>Second-3600</D:timeout><D:locktoken><D:href>{token}</D:href></D:locktoken></D:activelock></D:lockdiscovery></D:prop>"
            );
            resp.send("200 OK", &[("Lock-Token", format!("<{token}>")), ("Content-Type", "application/xml; charset=utf-8".into())], xml.as_bytes())
        }
        "UNLOCK" => resp.status("204 No Content"),
        // Windows sets file times after a copy; accepted and ignored
        "PROPPATCH" => {
            let xml = format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\"><D:response><D:href>{}</D:href><D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>",
                href(&rel, full.is_dir())
            );
            resp.send("207 Multi-Status", &[("Content-Type", "application/xml; charset=utf-8".into())], xml.as_bytes())
        }
        _ => resp.send("405 Method Not Allowed", &[("Allow", dav_allow.into())], b""),
    }
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    if from.is_dir() {
        fs::create_dir(to)?;
        for e in fs::read_dir(from)? {
            let e = e?;
            copy_tree(&e.path(), &to.join(e.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(from, to).map(|_| ())
    }
}

/// The share-relative path of a request path or Destination URL: percent-decoded components, no `.`/`..`.
fn rel_path(p: &str) -> Option<String> {
    let p = p.strip_prefix("http://").or_else(|| p.strip_prefix("https://")).map_or(p, |r| &r[r.find('/').unwrap_or(r.len())..]);
    let mut parts = Vec::new();
    for c in p.split('/').filter(|c| !c.is_empty()) {
        let c = percent_decode(c)?;
        if c == "." || c == ".." || c.contains(['/', '\\', ':', '\0']) {
            return None;
        }
        parts.push(c);
    }
    Some(parts.join("/"))
}

/// The file a share-relative path names, if it's inside the music folder (symlinks included).
fn resolve(ctx: &Ctx, rel: &str) -> Option<PathBuf> {
    let full = rel.split('/').filter(|c| !c.is_empty()).fold(ctx.root.clone(), |p, c| p.join(c));
    // the path, or for a new one its nearest existing folder, must really be inside (symlinks resolved)
    let existing = full.ancestors().find(|a| a.exists())?;
    fs::canonicalize(existing).ok()?.starts_with(&ctx.root).then_some(full)
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn percent_encode(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn href(rel: &str, dir: bool) -> String {
    let mut h = format!("/{}", percent_encode(rel));
    if dir && !h.ends_with('/') {
        h.push('/');
    }
    h
}

fn mime(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "m4a" | "m4b" | "aac" => "audio/mp4",
        "wav" | "rf64" | "bwf" => "audio/wav",
        "aif" | "aiff" => "audio/aiff",
        "wma" => "audio/x-ms-wma",
        "dsf" | "dff" => "audio/dsd",
        "mid" | "midi" => "audio/midi",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "txt" | "cue" | "lrc" | "m3u" | "m3u8" | "log" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn send_file(full: &Path, req: &Req, resp: &mut Resp) -> io::Result<()> {
    let Ok(mut f) = File::open(full) else { return resp.status("404 Not Found") };
    let size = f.metadata()?.len();
    let range = req.h("range").and_then(|r| r.strip_prefix("bytes=")).and_then(|r| {
        let (a, b) = r.split(',').next()?.split_once('-')?;
        let (a, b) = match (a.trim(), b.trim()) {
            ("", n) => (size.saturating_sub(n.parse().ok()?), size.checked_sub(1)?),
            (a, "") => (a.parse().ok()?, size.checked_sub(1)?),
            (a, b) => (a.parse().ok()?, b.parse::<u64>().ok()?.min(size.checked_sub(1)?)),
        };
        (a <= b).then_some((a, b))
    });
    let mut headers = vec![
        ("Content-Type", mime(full).to_string()),
        ("Accept-Ranges", "bytes".into()),
        ("Last-Modified", http_date(f.metadata()?.modified().unwrap_or(UNIX_EPOCH))),
        ("transferMode.dlna.org", "Streaming".into()),
        ("contentFeatures.dlna.org", "DLNA.ORG_OP=01;DLNA.ORG_FLAGS=01700000000000000000000000000000".into()),
    ];
    let (status, start, len) = match range {
        Some((a, b)) => {
            headers.push(("Content-Range", format!("bytes {a}-{b}/{size}")));
            ("206 Partial Content", a, b - a + 1)
        }
        None if req.h("range").is_some() => {
            return resp.send("416 Range Not Satisfiable", &[("Content-Range", format!("bytes */{size}"))], b"");
        }
        None => ("200 OK", 0, size),
    };
    let mut h = format!("HTTP/1.1 {status}\r\nServer: Snowbeat UPnP/1.0 DLNADOC/1.50\r\nContent-Length: {len}\r\n");
    for (k, v) in &headers {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    h.push_str("\r\n");
    resp.w.write_all(h.as_bytes())?;
    if !resp.head_only {
        f.seek(SeekFrom::Start(start))?;
        io::copy(&mut f.take(len), resp.w)?;
    }
    Ok(())
}

fn sorted_entries(dir: &Path) -> Vec<(String, bool, u64, SystemTime)> {
    let mut v: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let md = e.metadata().ok()?;
            (!name.starts_with('.')).then(|| (name, md.is_dir(), md.len(), md.modified().unwrap_or(UNIX_EPOCH)))
        })
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    v
}

/// A plain page for browsers: folders, then files with a player for each.
fn listing(ctx: &Ctx, rel: &str, full: &Path) -> String {
    let mut s = format!(
        "<!DOCTYPE html><meta charset=utf-8><meta name=viewport content=\"width=device-width\"><title>{0}</title><style>body{{font:16px system-ui;max-width:50em;margin:1em auto;padding:0 1em}}a{{display:block;padding:.4em 0}}audio{{width:100%}}</style><h1>{0}</h1><p>/{1}</p>",
        xml_escape(&ctx.cfg.name),
        xml_escape(rel)
    );
    if !rel.is_empty() {
        let up = rel.rsplit_once('/').map_or("", |(a, _)| a);
        s.push_str(&format!("<a href=\"{}\">⬆ Up</a>", href(up, true)));
    }
    for (name, dir, _, _) in sorted_entries(full) {
        let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        if dir {
            s.push_str(&format!("<a href=\"{}\">📁 {}</a>", href(&child, true), xml_escape(&name)));
        } else if is_music(Path::new(&name)) {
            s.push_str(&format!("<a href=\"{0}\">🎵 {1}</a><audio controls preload=none src=\"{0}\"></audio>", href(&child, false), xml_escape(&name)));
        } else {
            s.push_str(&format!("<a href=\"{}\">{}</a>", href(&child, false), xml_escape(&name)));
        }
    }
    s
}

fn is_music(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| crate::EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

fn propfind(rel: &str, full: &Path, depth1: bool) -> String {
    let mut s = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">");
    let entry = |s: &mut String, rel: &str, name: &str, dir: bool, len: u64, modified: SystemTime| {
        s.push_str(&format!("<D:response><D:href>{}</D:href><D:propstat><D:prop><D:displayname>{}</D:displayname>", href(rel, dir), xml_escape(name)));
        if dir {
            s.push_str("<D:resourcetype><D:collection/></D:resourcetype>");
        } else {
            s.push_str(&format!("<D:resourcetype/><D:getcontentlength>{len}</D:getcontentlength><D:getcontenttype>{}</D:getcontenttype>", mime(Path::new(name))));
        }
        s.push_str(&format!(
            "<D:getlastmodified>{}</D:getlastmodified><D:supportedlock><D:lockentry><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry></D:supportedlock></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
            http_date(modified)
        ));
    };
    let md = fs::metadata(full).ok();
    let name = rel.rsplit('/').next().unwrap_or("");
    entry(&mut s, rel, name, full.is_dir(), md.as_ref().map_or(0, |m| m.len()), md.and_then(|m| m.modified().ok()).unwrap_or(UNIX_EPOCH));
    if depth1 && full.is_dir() {
        for (n, dir, len, modified) in sorted_entries(full) {
            let child = if rel.is_empty() { n.clone() } else { format!("{rel}/{n}") };
            entry(&mut s, &child, &n, dir, len, modified);
        }
    }
    s.push_str("</D:multistatus>");
    s
}

/// RFC 1123 date, e.g. "Sun, 06 Nov 1994 08:49:37 GMT".
fn http_date(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rem) = (secs / 86400, secs % 86400);
    // civil-from-days (Howard Hinnant)
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    const WD: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MO: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{}, {:02} {} {} {:02}:{:02}:{:02} GMT", WD[(days % 7) as usize], d, MO[(m - 1) as usize], y, rem / 3600, rem / 60 % 60, rem % 60)
}

// ---------------------------------------------------------------- DLNA / UPnP

const MEDIA_SERVER: &str = "urn:schemas-upnp-org:device:MediaServer:1";
const CONTENT_DIRECTORY: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";
const CONNECTION_MANAGER: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";

fn description(ctx: &Ctx) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<root xmlns="urn:schemas-upnp-org:device-1-0" xmlns:dlna="urn:schemas-dlna-org:device-1-0"><specVersion><major>1</major><minor>0</minor></specVersion><device><deviceType>{MEDIA_SERVER}</deviceType><dlna:X_DLNADOC>DMS-1.50</dlna:X_DLNADOC><friendlyName>{}</friendlyName><manufacturer>Snowbeat</manufacturer><modelName>Snowbeat</modelName><UDN>{}</UDN><serviceList><service><serviceType>{CONTENT_DIRECTORY}</serviceType><serviceId>urn:upnp-org:serviceId:ContentDirectory</serviceId><SCPDURL>/dlna/cd.xml</SCPDURL><controlURL>/dlna/cd</controlURL><eventSubURL>/dlna/events</eventSubURL></service><service><serviceType>{CONNECTION_MANAGER}</serviceType><serviceId>urn:upnp-org:serviceId:ConnectionManager</serviceId><SCPDURL>/dlna/cm.xml</SCPDURL><controlURL>/dlna/cm</controlURL><eventSubURL>/dlna/events</eventSubURL></service></serviceList></device></root>"#,
        xml_escape(&ctx.cfg.name),
        ctx.uuid
    )
}

/// An action's arguments: name, is an output, state variable.
type Args<'a> = &'a [(&'a str, bool, &'a str)];

fn scpd(actions: &[(&str, Args)], vars: &[(&str, &str)]) -> String {
    let mut s = String::from(r#"<?xml version="1.0" encoding="utf-8"?><scpd xmlns="urn:schemas-upnp-org:service-1-0"><specVersion><major>1</major><minor>0</minor></specVersion><actionList>"#);
    for (name, args) in actions {
        s.push_str(&format!("<action><name>{name}</name><argumentList>"));
        for (a, out, var) in *args {
            s.push_str(&format!("<argument><name>{a}</name><direction>{}</direction><relatedStateVariable>{var}</relatedStateVariable></argument>", if *out { "out" } else { "in" }));
        }
        s.push_str("</argumentList></action>");
    }
    s.push_str("</actionList><serviceStateTable>");
    for (v, t) in vars {
        s.push_str(&format!("<stateVariable sendEvents=\"no\"><name>{v}</name><dataType>{t}</dataType></stateVariable>"));
    }
    s.push_str("</serviceStateTable></scpd>");
    s
}

fn cd_scpd() -> String {
    scpd(
        &[
            (
                "Browse",
                &[
                    ("ObjectID", false, "A_ARG_TYPE_ObjectID"),
                    ("BrowseFlag", false, "A_ARG_TYPE_BrowseFlag"),
                    ("Filter", false, "A_ARG_TYPE_Filter"),
                    ("StartingIndex", false, "A_ARG_TYPE_Index"),
                    ("RequestedCount", false, "A_ARG_TYPE_Count"),
                    ("SortCriteria", false, "A_ARG_TYPE_SortCriteria"),
                    ("Result", true, "A_ARG_TYPE_Result"),
                    ("NumberReturned", true, "A_ARG_TYPE_Count"),
                    ("TotalMatches", true, "A_ARG_TYPE_Count"),
                    ("UpdateID", true, "A_ARG_TYPE_UpdateID"),
                ],
            ),
            ("GetSearchCapabilities", &[("SearchCaps", true, "SearchCapabilities")]),
            ("GetSortCapabilities", &[("SortCaps", true, "SortCapabilities")]),
            ("GetSystemUpdateID", &[("Id", true, "SystemUpdateID")]),
        ],
        &[
            ("A_ARG_TYPE_ObjectID", "string"),
            ("A_ARG_TYPE_BrowseFlag", "string"),
            ("A_ARG_TYPE_Filter", "string"),
            ("A_ARG_TYPE_Index", "ui4"),
            ("A_ARG_TYPE_Count", "ui4"),
            ("A_ARG_TYPE_SortCriteria", "string"),
            ("A_ARG_TYPE_Result", "string"),
            ("A_ARG_TYPE_UpdateID", "ui4"),
            ("SearchCapabilities", "string"),
            ("SortCapabilities", "string"),
            ("SystemUpdateID", "ui4"),
        ],
    )
}

fn cm_scpd() -> String {
    scpd(
        &[
            ("GetProtocolInfo", &[("Source", true, "SourceProtocolInfo"), ("Sink", true, "SinkProtocolInfo")]),
            ("GetCurrentConnectionIDs", &[("ConnectionIDs", true, "CurrentConnectionIDs")]),
        ],
        &[("SourceProtocolInfo", "string"), ("SinkProtocolInfo", "string"), ("CurrentConnectionIDs", "string")],
    )
}

/// The text of `<tag>…</tag>` in a SOAP body (namespace prefixes ignored).
fn soap_arg(body: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let Some(i) = body.find(&open) else { return String::new() };
    let Some(gt) = body[i..].find('>') else { return String::new() };
    let start = i + gt + 1;
    if body[i..start].ends_with("/>") {
        return String::new();
    }
    let end = body[start..].find("</").map_or(body.len(), |e| start + e);
    body[start..end].replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

fn soap_reply(service: &str, action: &str, args: &[(&str, String)]) -> String {
    let mut s = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:{action}Response xmlns:u="{service}">"#
    );
    for (k, v) in args {
        s.push_str(&format!("<{k}>{}</{k}>", xml_escape(v)));
    }
    s.push_str(&format!("</u:{action}Response></s:Body></s:Envelope>"));
    s
}

fn dlna(ctx: &Ctx, rest: &str, req: &Req, body: &mut Body, resp: &mut Resp) -> io::Result<()> {
    let xml = |r: &mut Resp, s: String| r.send("200 OK", &[("Content-Type", "text/xml; charset=\"utf-8\"".into())], s.as_bytes());
    match (req.method.as_str(), rest) {
        ("GET" | "HEAD", "desc.xml") => xml(resp, description(ctx)),
        ("GET" | "HEAD", "cd.xml") => xml(resp, cd_scpd()),
        ("GET" | "HEAD", "cm.xml") => xml(resp, cm_scpd()),
        // no evented variables worth sending; accept subscriptions so clients don't give up
        ("SUBSCRIBE", _) => resp.send("200 OK", &[("SID", format!("{}-sub", ctx.uuid)), ("TIMEOUT", "Second-1800".into())], b""),
        ("UNSUBSCRIBE", _) => resp.status("200 OK"),
        ("POST", "cd" | "cm") => {
            let mut b = String::new();
            body.take(1 << 20).read_to_string(&mut b)?;
            let action = req.h("soapaction").and_then(|a| a.trim_matches('"').rsplit('#').next()).unwrap_or("").to_string();
            let service = if rest == "cd" { CONTENT_DIRECTORY } else { CONNECTION_MANAGER };
            let host = req.h("host").unwrap_or("").to_string();
            let reply = match action.as_str() {
                "Browse" => {
                    let (result, n, total) = browse(ctx, &host, &soap_arg(&b, "ObjectID"), soap_arg(&b, "BrowseFlag") == "BrowseMetadata", soap_arg(&b, "StartingIndex").parse().unwrap_or(0), soap_arg(&b, "RequestedCount").parse().unwrap_or(0));
                    soap_reply(service, "Browse", &[("Result", result), ("NumberReturned", n.to_string()), ("TotalMatches", total.to_string()), ("UpdateID", "1".into())])
                }
                "GetSearchCapabilities" => soap_reply(service, &action, &[("SearchCaps", String::new())]),
                "GetSortCapabilities" => soap_reply(service, &action, &[("SortCaps", String::new())]),
                "GetSystemUpdateID" => soap_reply(service, &action, &[("Id", "1".into())]),
                "GetProtocolInfo" => soap_reply(service, &action, &[("Source", "http-get:*:audio/mpeg:*,http-get:*:audio/flac:*,http-get:*:audio/mp4:*,http-get:*:audio/ogg:*,http-get:*:audio/wav:*,http-get:*:*:*".into()), ("Sink", String::new())]),
                "GetCurrentConnectionIDs" => soap_reply(service, &action, &[("ConnectionIDs", "0".into())]),
                _ => {
                    return resp.send(
                        "500 Internal Server Error",
                        &[("Content-Type", "text/xml; charset=\"utf-8\"".into())],
                        br#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>401</errorCode><errorDescription>Invalid Action</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#,
                    );
                }
            };
            xml(resp, reply)
        }
        _ => resp.status("404 Not Found"),
    }
}

/// Browse by folder: object ids are share-relative paths ("0" is the music folder itself).
fn browse(ctx: &Ctx, host: &str, id: &str, metadata: bool, start: usize, count: usize) -> (String, usize, usize) {
    let rel = if id == "0" { String::new() } else { id.to_string() };
    let mut didl = String::from(r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/">"#);
    let Some(full) = rel_path(&rel).filter(|r| *r == rel).and_then(|r| resolve(ctx, &r)).filter(|f| f.exists()) else {
        didl.push_str("</DIDL-Lite>");
        return (didl, 0, 0);
    };
    let parent_of = |r: &str| if r.is_empty() { "-1".to_string() } else { r.rsplit_once('/').map_or("0".to_string(), |(a, _)| a.to_string()) };
    let id_of = |r: &str| if r.is_empty() { "0".to_string() } else { r.to_string() };
    let push = |didl: &mut String, r: &str, name: &str, dir: bool, len: u64| {
        let (idx, title) = (xml_escape(&id_of(r)), xml_escape(name));
        let parent = xml_escape(&parent_of(r));
        if dir {
            didl.push_str(&format!(r#"<container id="{idx}" parentID="{parent}" restricted="1" searchable="0"><dc:title>{title}</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>"#));
        } else {
            let p = Path::new(name);
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
            let m = mime(p);
            didl.push_str(&format!(
                r#"<item id="{idx}" parentID="{parent}" restricted="1"><dc:title>{}</dc:title><upnp:class>object.item.audioItem.musicTrack</upnp:class><res protocolInfo="http-get:*:{m}:DLNA.ORG_OP=01;DLNA.ORG_FLAGS=01700000000000000000000000000000" size="{len}">http://{}{}</res></item>"#,
                xml_escape(stem),
                xml_escape(host),
                xml_escape(&href(r, false))
            ));
        }
    };
    if metadata {
        let name = if rel.is_empty() { ctx.cfg.name.clone() } else { rel.rsplit('/').next().unwrap_or("").to_string() };
        push(&mut didl, &rel, &name, full.is_dir(), fs::metadata(&full).map_or(0, |m| m.len()));
        didl.push_str("</DIDL-Lite>");
        return (didl, 1, 1);
    }
    let kids: Vec<_> = sorted_entries(&full).into_iter().filter(|(n, dir, _, _)| *dir || is_music(Path::new(n))).collect();
    let total = kids.len();
    let take = if count == 0 { usize::MAX } else { count };
    let mut n = 0;
    for (name, dir, len, _) in kids.into_iter().skip(start).take(take) {
        let r = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        push(&mut didl, &r, &name, dir, len);
        n += 1;
    }
    didl.push_str("</DIDL-Lite>");
    (didl, n, total)
}

const SSDP: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900);

fn targets(ctx: &Ctx) -> [String; 5] {
    ["upnp:rootdevice".into(), ctx.uuid.clone(), MEDIA_SERVER.into(), CONTENT_DIRECTORY.into(), CONNECTION_MANAGER.into()]
}

fn usn(ctx: &Ctx, nt: &str) -> String {
    if nt == ctx.uuid { nt.to_string() } else { format!("{}::{nt}", ctx.uuid) }
}

fn announce(ctx: &Ctx, lan: Ipv4Addr, port: u16, nts: &str) {
    let Ok(s) = UdpSocket::bind((lan, 0)) else { return };
    let _ = s.set_multicast_ttl_v4(2);
    for nt in targets(ctx) {
        let msg = format!(
            "NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nCACHE-CONTROL: max-age=1800\r\nLOCATION: http://{lan}:{port}/dlna/desc.xml\r\nNT: {nt}\r\nNTS: {nts}\r\nSERVER: Snowbeat UPnP/1.0 DLNADOC/1.50\r\nUSN: {}\r\n\r\n",
            usn(ctx, &nt)
        );
        let _ = s.send_to(msg.as_bytes(), SSDP);
    }
}

/// Answers DLNA searches and announces the server every 30 s. Without a password only: DLNA has no logins.
fn ssdp_loop(ctx: Arc<Ctx>, port: u16) {
    if !ctx.cfg.password.is_empty() {
        return;
    }
    // shortcut: plain std can't share port 1900 (SO_REUSEADDR) with another SSDP service; when it's taken,
    // clients still find us by the periodic announcements, just more slowly
    let listen = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 1900)).ok();
    if let Some(l) = &listen {
        let _ = l.join_multicast_v4(&Ipv4Addr::new(239, 255, 255, 250), &lan_ip().unwrap_or(Ipv4Addr::UNSPECIFIED));
        let _ = l.set_read_timeout(Some(Duration::from_secs(1)));
    } else {
        player_decode::log("share: port 1900 is busy, so DLNA devices find this server only by its announcements");
    }
    let mut last_notify: Option<std::time::Instant> = None;
    let mut buf = [0u8; 2048];
    while !ctx.stop.load(Ordering::Relaxed) {
        if last_notify.is_none_or(|t| t.elapsed() > Duration::from_secs(30)) {
            if let Some(lan) = lan_ip() {
                announce(&ctx, lan, port, "ssdp:alive");
            }
            last_notify = Some(std::time::Instant::now());
        }
        let Some(l) = &listen else {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        };
        let Ok((n, from)) = l.recv_from(&mut buf) else { continue };
        let msg = String::from_utf8_lossy(&buf[..n]);
        if !msg.starts_with("M-SEARCH") {
            continue;
        }
        let st = msg.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("ST")).map(|(_, v)| v.trim().to_string())).unwrap_or_default();
        let all = targets(&ctx);
        let matches: Vec<&String> = if st == "ssdp:all" { all.iter().collect() } else { all.iter().filter(|t| **t == st).collect() };
        // reply from the address the asker can reach
        let Ok(reply) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else { continue };
        let _ = reply.connect(from);
        let Ok(SocketAddr::V4(local)) = reply.local_addr() else { continue };
        for t in matches {
            let r = format!(
                "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nDATE: {}\r\nEXT:\r\nLOCATION: http://{}:{port}/dlna/desc.xml\r\nSERVER: Snowbeat UPnP/1.0 DLNADOC/1.50\r\nST: {t}\r\nUSN: {}\r\n\r\n",
                http_date(SystemTime::now()),
                local.ip(),
                usn(&ctx, t)
            );
            let _ = reply.send(r.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(port: u16, req: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    fn setup(write: bool, password: &str) -> (PathBuf, Share) {
        // reused (and cleared) every run, one for each test: they run side by side
        static TESTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!("snowbeat-share-{}", TESTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Album One")).unwrap();
        fs::write(root.join("Album One/01 Song.mp3"), b"0123456789").unwrap();
        fs::write(root.join("secret.txt"), b"x").unwrap();
        let share = start(Config { root: root.clone(), port: 0, write, password: password.into(), name: "Test Share".into() }).unwrap();
        (root, share)
    }

    #[test]
    fn serves_files_ranges_and_webdav_listings() {
        let (_root, sh) = setup(false, "");
        let p = sh.port();
        let r = http(p, "GET /Album%20One/01%20Song.mp3 HTTP/1.1\r\nRange: bytes=2-5\r\nConnection: close\r\n\r\n");
        assert!(r.starts_with("HTTP/1.1 206"), "{r}");
        assert!(r.contains("Content-Range: bytes 2-5/10") && r.ends_with("2345"), "{r}");
        let r = http(p, "PROPFIND /Album%20One/ HTTP/1.1\r\nDepth: 1\r\nConnection: close\r\n\r\n");
        assert!(r.starts_with("HTTP/1.1 207") && r.contains("/Album%20One/01%20Song.mp3") && r.contains("<D:getcontentlength>10<"), "{r}");
        // a web page's own name made to point here
        assert!(http(p, "GET / HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 403"));
        for host in ["192.168.0.5:8080", "[fe80::1]:80", "pixel", "pixel.local"] {
            assert!(http(p, &format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")).starts_with("HTTP/1.1 200"), "{host}");
        }
        // read-only: no writes, no escaping the folder
        assert!(http(p, "DELETE /secret.txt HTTP/1.1\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 403"));
        assert!(http(p, "GET /../../etc/passwd HTTP/1.1\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 400"));
        assert!(http(p, "GET /%2e%2e/x HTTP/1.1\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 400"));
        // DLNA browse lists folders and music only
        let soap = r#"<?xml version="1.0"?><s:Envelope><s:Body><u:Browse><ObjectID>0</ObjectID><BrowseFlag>BrowseDirectChildren</BrowseFlag><StartingIndex>0</StartingIndex><RequestedCount>0</RequestedCount></u:Browse></s:Body></s:Envelope>"#;
        let r = http(p, &format!("POST /dlna/cd HTTP/1.1\r\nHost: 10.0.0.5:{p}\r\nSOAPACTION: \"{CONTENT_DIRECTORY}#Browse\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{soap}", soap.len()));
        assert!(r.contains("Album One") && !r.contains("secret") && r.contains("<TotalMatches>1</TotalMatches>"), "{r}");
        let soap = soap.replace(">0<", ">Album One<").replace("<StartingIndex>Album One<", "<StartingIndex>0<").replace("<RequestedCount>Album One<", "<RequestedCount>0<");
        let r = http(p, &format!("POST /dlna/cd HTTP/1.1\r\nHost: 10.0.0.5:{p}\r\nSOAPACTION: \"{CONTENT_DIRECTORY}#Browse\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{soap}", soap.len()));
        assert!(r.contains("http://10.0.0.5:") && r.contains("/Album%20One/01%20Song.mp3") && r.contains("musicTrack"), "{r}");
    }

    #[test]
    fn writes_need_the_password() {
        let (root, sh) = setup(true, "hunter2");
        let p = sh.port();
        assert!(http(p, "GET / HTTP/1.1\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 401"));
        let auth = base64::engine::general_purpose::STANDARD.encode("me:hunter2");
        let put = http(p, &format!("PUT /New/a.mp3 HTTP/1.1\r\nAuthorization: Basic {auth}\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc"));
        assert!(put.starts_with("HTTP/1.1 409"), "no folder yet: {put}");
        assert!(http(p, &format!("MKCOL /New HTTP/1.1\r\nAuthorization: Basic {auth}\r\nConnection: close\r\n\r\n")).starts_with("HTTP/1.1 201"));
        let put = http(p, &format!("PUT /New/a.mp3 HTTP/1.1\r\nAuthorization: Basic {auth}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nab\r\n1\r\nc\r\n0\r\n\r\n"));
        assert!(put.starts_with("HTTP/1.1 201"), "{put}");
        assert_eq!(fs::read(root.join("New/a.mp3")).unwrap(), b"abc");
        // an upload cut off partway, with a length or in chunks, leaves the song that was there
        for cut in ["Content-Length: 100\r\n\r\nxy", "Transfer-Encoding: chunked\r\n\r\n5\r\nxy", "Transfer-Encoding: chunked\r\n\r\n2\r\nxy\r\n"] {
            let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
            s.write_all(format!("PUT /New/a.mp3 HTTP/1.1\r\nAuthorization: Basic {auth}\r\n{cut}").as_bytes()).unwrap();
            s.shutdown(std::net::Shutdown::Write).unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            assert!(out.starts_with("HTTP/1.1 507"), "{out}");
            assert_eq!(fs::read(root.join("New/a.mp3")).unwrap(), b"abc");
            assert!(!root.join("New/.part-a.mp3").exists());
        }
        let mv = http(p, &format!("MOVE /New/a.mp3 HTTP/1.1\r\nAuthorization: Basic {auth}\r\nDestination: http://x:{p}/New/b.mp3\r\nConnection: close\r\n\r\n"));
        assert!(mv.starts_with("HTTP/1.1 201") && root.join("New/b.mp3").exists(), "{mv}");
        let esc = http(p, &format!("MOVE /New/b.mp3 HTTP/1.1\r\nAuthorization: Basic {auth}\r\nDestination: http://x:{p}/../b.mp3\r\nConnection: close\r\n\r\n"));
        assert!(esc.starts_with("HTTP/1.1 400"), "{esc}");
        // a rename that only changes case keeps the folder (case-insensitive storage saw it as already there)
        let mv = http(p, &format!("MOVE /New HTTP/1.1\r\nAuthorization: Basic {auth}\r\nDestination: http://x:{p}/new\r\nConnection: close\r\n\r\n"));
        assert!(mv.starts_with("HTTP/1.1 201") && fs::read(root.join("new/b.mp3")).is_ok(), "{mv}");
        let mv = http(p, &format!("MOVE /new HTTP/1.1\r\nAuthorization: Basic {auth}\r\nDestination: http://x:{p}/New\r\nConnection: close\r\n\r\n"));
        assert!(mv.starts_with("HTTP/1.1 201"), "{mv}");
        // a folder moved over the one it's in is refused instead of deleting both; one copied over another replaces it
        fs::create_dir_all(root.join("Al/Al")).unwrap();
        fs::write(root.join("Al/Al/s.mp3"), b"song").unwrap();
        let req = |m: &str, from: &str, to: &str| http(p, &format!("{m} {from} HTTP/1.1\r\nAuthorization: Basic {auth}\r\nDestination: http://x:{p}{to}\r\nConnection: close\r\n\r\n"));
        assert!(req("MOVE", "/Al/Al", "/Al").starts_with("HTTP/1.1 409") && req("MOVE", "/Al/Al/s.mp3", "/Al").starts_with("HTTP/1.1 409"));
        fs::create_dir_all(root.join("Other")).unwrap();
        fs::write(root.join("Other/old.mp3"), b"old").unwrap();
        assert!(req("COPY", "/Al/Al", "/Other").starts_with("HTTP/1.1 204"));
        assert!(root.join("Al/Al/s.mp3").exists() && root.join("Other/s.mp3").exists() && !root.join("Other/old.mp3").exists() && !root.join(".part-old-Other").exists());
        // copying a folder into itself is refused instead of filling the disk
        let cp = http(p, &format!("COPY /New HTTP/1.1\r\nAuthorization: Basic {auth}\r\nDestination: http://x:{p}/New/inner\r\nConnection: close\r\n\r\n"));
        assert!(cp.starts_with("HTTP/1.1 409") && !root.join("New/inner").exists(), "{cp}");
        assert!(http(p, &format!("DELETE /New HTTP/1.1\r\nAuthorization: Basic {auth}\r\nConnection: close\r\n\r\n")).starts_with("HTTP/1.1 204"));
        assert!(!root.join("New").exists());
        // DLNA is off behind a password (DLNA devices can't send one)
        assert!(http(p, "GET /dlna/desc.xml HTTP/1.1\r\nConnection: close\r\n\r\n").starts_with("HTTP/1.1 403"));
    }

    #[test]
    fn an_endless_line_is_cut_off() {
        let (_root, sh) = setup(false, "");
        let mut s = TcpStream::connect(("127.0.0.1", sh.port())).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // 64 KB with no newline: the server hangs up after 8 KB; before, it kept reading and waited for more
        let _ = s.write_all(&vec![b'A'; 64 * 1024]);
        let mut out = Vec::new();
        let r = s.read_to_end(&mut out);
        assert!(!r.is_err_and(|e| matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)), "still reading");
    }

    #[test]
    fn dates_format() {
        assert_eq!(http_date(UNIX_EPOCH + Duration::from_secs(784_111_777)), "Sun, 06 Nov 1994 08:49:37 GMT");
    }
}
