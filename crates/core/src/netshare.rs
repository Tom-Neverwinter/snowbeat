//! Getting music from other network shares: find DLNA media servers, browse them or a WebDAV address, and copy a
//! folder into the music folder so it plays offline (in the car) with its tags, covers and seeking.

use std::net::{Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// A WebDAV folder URL.
    Dav,
    /// A DLNA ContentDirectory control URL.
    Dlna,
    /// smb://host/share/folder
    Smb,
    /// An OpenSubsonic server (Navidrome, Airsonic, Gonic…): its base address.
    Subsonic,
    /// A Jellyfin server: its base address.
    Jellyfin,
}

#[derive(Clone, Debug)]
pub struct Server {
    pub name: String,
    pub kind: Kind,
    pub url: String,
    pub user: String,
    pub password: String,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    /// WebDAV: the URL. DLNA: a folder's object id, a file's download URL.
    pub id: String,
    pub size: u64,
}

fn is_music(name: &str) -> bool {
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    crate::EXTENSIONS.contains(&ext.as_str())
}

/// Files worth copying with the music.
fn wanted(name: &str) -> bool {
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    crate::EXTENSIONS.contains(&ext.as_str()) || matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "cue" | "lrc" | "m3u" | "m3u8" | "psflib")
}

fn auth_header(s: &Server) -> Option<String> {
    // Subsonic signs each request in its query instead, Jellyfin sends a token from its own login
    (!matches!(s.kind, Kind::Subsonic | Kind::Jellyfin) && (!s.user.is_empty() || !s.password.is_empty())).then(|| format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", s.user, s.password))))
}

fn request(s: &Server, method: &str, url: &str, extra: &[(&str, &str)], body: &[u8]) -> Result<crate::net::Response, String> {
    let auth = auth_header(s);
    let mut h: Vec<(&str, &str)> = extra.to_vec();
    if let Some(a) = &auth {
        h.push(("Authorization", a));
    }
    let res = crate::net::send(&crate::net::share_agent(), method, url, &h, body).map_err(|e| crate::net::error_text(&e))?;
    match res.status().as_u16() {
        200..=299 => Ok(res),
        401 | 403 => Err("the share wants a different user name or password".into()),
        c => Err(format!("the share answered HTTP {c}")),
    }
}

fn text(res: crate::net::Response) -> Result<String, String> {
    let mut res = res;
    res.body_mut().with_config().limit(16 << 20).read_to_string().map_err(|e| crate::net::error_text(&e))
}

/// `scheme://host:port` of a URL.
fn origin(url: &str) -> &str {
    let after = url.find("://").map_or(0, |i| i + 3);
    &url[..url[after..].find('/').map_or(url.len(), |i| after + i)]
}

/// A link in a page, made absolute.
fn absolute(base: &str, link: &str) -> String {
    if link.contains("://") {
        link.to_string()
    } else if link.starts_with('/') {
        format!("{}{link}", origin(base))
    } else {
        format!("{}/{link}", base.rsplit_once('/').map_or(base, |(a, _)| a))
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match (b[i], b.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok())) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What's in a folder: subfolders first, then files, by name.
pub fn list(s: &Server, id: &str) -> Result<Vec<Entry>, String> {
    let mut v = match s.kind {
        Kind::Dav => dav_list(s, if id.is_empty() { &s.url } else { id })?,
        Kind::Dlna => dlna_list(s, if id.is_empty() { "0" } else { id })?,
        Kind::Smb => smb_list(s, if id.is_empty() { &s.url } else { id })?,
        Kind::Subsonic => sub_list(s, id)?,
        Kind::Jellyfin => jf_list(s, id)?,
    };
    v.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    number_doubles(&mut v);
    Ok(v)
}

/// Two files called "01 Intro.flac" (a server's CD1 and CD2 in one list) would be copied to one: the second becomes
/// "01 Intro (2).flac". The same for two albums of one name.
fn number_doubles(v: &mut [Entry]) {
    let mut taken = std::collections::HashSet::new();
    for e in v.iter_mut() {
        let (base, ext) = e.name.rsplit_once('.').filter(|_| !e.dir).map_or((e.name.clone(), String::new()), |(b, x)| (b.to_string(), format!(".{x}")));
        let mut k = 2;
        while !taken.insert(safe_name(&e.name).to_lowercase()) {
            e.name = format!("{base} ({k}){ext}");
            k += 1;
        }
    }
}

fn dav_list(s: &Server, url: &str) -> Result<Vec<Entry>, String> {
    let url = if url.ends_with('/') { url.to_string() } else { format!("{url}/") };
    let body = br#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/><D:getcontentlength/><D:displayname/></D:prop></D:propfind>"#;
    let xml = text(request(s, "PROPFIND", &url, &[("Depth", "1"), ("Content-Type", "application/xml; charset=utf-8")], body)?)?;
    let doc = roxmltree::Document::parse(&xml).map_err(|_| "the share's folder list didn't parse".to_string())?;
    let own_path = percent_decode(&url[origin(&url).len()..]);
    let mut out = Vec::new();
    for r in doc.descendants().filter(|n| n.tag_name().name() == "response") {
        let find = |name: &str| r.descendants().find(|n| n.tag_name().name() == name);
        let Some(href) = find("href").and_then(|n| n.text()) else { continue };
        let full = absolute(&url, href.trim());
        let path = &full[origin(&full).len()..];
        // on the address the user typed, whatever the server calls itself: the password goes nowhere else
        let full = format!("{}{path}", origin(&url));
        let path = percent_decode(path);
        if path.trim_end_matches('/') == own_path.trim_end_matches('/') {
            continue;
        }
        let dir = find("collection").is_some();
        let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
        if name.is_empty() || name.starts_with('.') || (!dir && !wanted(&name)) {
            continue;
        }
        let size = find("getcontentlength").and_then(|n| n.text()).and_then(|t| t.trim().parse().ok()).unwrap_or(0);
        out.push(Entry { name, dir, id: full, size });
    }
    Ok(out)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn dlna_list(s: &Server, id: &str) -> Result<Vec<Entry>, String> {
    let mut out = Vec::new();
    let (mut start, mut last) = (0, String::new());
    loop {
        let soap = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><ObjectID>{}</ObjectID><BrowseFlag>BrowseDirectChildren</BrowseFlag><Filter>*</Filter><StartingIndex>{start}</StartingIndex><RequestedCount>200</RequestedCount><SortCriteria></SortCriteria></u:Browse></s:Body></s:Envelope>"#,
            xml_escape(id)
        );
        let xml = text(request(
            s,
            "POST",
            &s.url,
            &[("Content-Type", "text/xml; charset=\"utf-8\""), ("SOAPACTION", "\"urn:schemas-upnp-org:service:ContentDirectory:1#Browse\"")],
            soap.as_bytes(),
        )?)?;
        let doc = roxmltree::Document::parse(&xml).map_err(|_| "the server's answer didn't parse".to_string())?;
        let field = |name: &str| doc.descendants().find(|n| n.tag_name().name() == name).and_then(|n| n.text()).unwrap_or("").to_string();
        let (result, returned, total) = (field("Result"), field("NumberReturned").parse::<usize>().unwrap_or(0), field("TotalMatches").parse::<usize>().unwrap_or(0));
        // a server that sends the same page again would never end
        if result == last && start > 0 {
            break;
        }
        let didl = roxmltree::Document::parse(&result).map_err(|_| "the server's folder list didn't parse".to_string())?;
        for n in didl.root_element().children().filter(|n| n.is_element()) {
            let title = n.descendants().find(|c| c.tag_name().name() == "title").and_then(|c| c.text()).unwrap_or("").trim().to_string();
            let oid = n.attribute("id").unwrap_or("").to_string();
            if n.tag_name().name() == "container" {
                out.push(Entry { name: title, dir: true, id: oid, size: 0 });
            } else if let Some(res) = n.children().find(|c| c.tag_name().name() == "res" && c.attribute("protocolInfo").is_some_and(|p| p.contains("audio") || p.contains("*:*:*"))) {
                let url = res.text().unwrap_or("").trim().to_string();
                // name the copy after the title, with the file type the server gives
                let path_ext = url.split('?').next().and_then(|u| Path::new(u).extension()).and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase());
                let mime_ext = res.attribute("protocolInfo").and_then(|p| p.split(':').nth(2)).and_then(ext_for_mime);
                let Some(ext) = path_ext.filter(|e| wanted(&format!("x.{e}"))).or(mime_ext.map(String::from)) else { continue };
                let size = res.attribute("size").and_then(|v| v.parse().ok()).unwrap_or(0);
                out.push(Entry { name: format!("{}.{ext}", safe_name(&title)), dir: false, id: url, size });
            }
        }
        start += returned;
        // a total of 0 means the server doesn't know it
        if returned == 0 || (total > 0 && start >= total) {
            break;
        }
        if out.len() > 100_000 {
            return Err("the server's folder list doesn't end".into());
        }
        last = result;
    }
    Ok(out)
}

fn ext_for_mime(m: &str) -> Option<&'static str> {
    Some(match m.split(';').next()?.trim() {
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" => "m4a",
        "audio/ogg" | "application/ogg" => "ogg",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/x-ms-wma" => "wma",
        "audio/aiff" | "audio/x-aiff" => "aiff",
        _ => return None,
    })
}

/// A name that's a valid file name everywhere.
fn safe_name(s: &str) -> String {
    let n: String = s.chars().map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() { '_' } else { c }).collect();
    let n = n.trim().trim_matches('.').to_string();
    if n.is_empty() { "untitled".into() } else { n }
}

/// What [`copy_folder`] did.
#[derive(Debug, Default, PartialEq)]
pub struct Copied {
    pub files: usize,
    /// Left alone: a different file of that name was already there (another album's song, or this one with its tags
    /// edited since).
    pub kept: usize,
}

/// Copies a folder (and its subfolders) into `dest`. A file already there is never replaced. `progress` gets a line
/// of status now and then.
pub fn copy_folder(s: &Server, id: &str, dest: &Path, progress: &dyn Fn(String), stop: &AtomicBool) -> Result<Copied, String> {
    let mut copied = Copied::default();
    copy_into(s, id, dest, progress, stop, &mut copied, 0)?;
    Ok(copied)
}

fn copy_into(s: &Server, id: &str, dest: &Path, progress: &dyn Fn(String), stop: &AtomicBool, copied: &mut Copied, depth: usize) -> Result<(), String> {
    if depth > 12 {
        return Ok(());
    }
    std::fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    for e in list(s, id)? {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".into());
        }
        let to = dest.join(safe_name(&e.name));
        if e.dir {
            copy_into(s, &e.id, &to, progress, stop, copied, depth + 1)?;
            continue;
        }
        if let Ok(m) = std::fs::metadata(&to) {
            copied.kept += usize::from(e.size > 0 && m.len() != e.size);
            continue;
        }
        progress(format!("Copying {}", e.name));
        match download(s, &e.id, &to) {
            Ok(()) => copied.files += 1,
            // a cover or lyrics file Android won't let us create next to the music isn't worth stopping for
            Err(err) if is_music(&e.name) => return Err(err),
            Err(err) => player_decode::log(&format!("netshare: skipped {err}")),
        }
    }
    Ok(())
}

/// A Subsonic API address with the login (token = md5(password + salt), so the password itself isn't sent).
fn sub_url(s: &Server, method: &str, query: &str) -> String {
    use md5::{Digest, Md5};
    let salt = format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    let token: String = Md5::digest(format!("{}{salt}", s.password)).iter().map(|b| format!("{b:02x}")).collect();
    let user: String = s.user.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    format!("{}/rest/{method}?u={user}&t={token}&s={salt}&v=1.16.1&c=Snowbeat&f=json{query}", s.url.trim_end_matches('/'))
}

/// Calls a Subsonic method; its `subsonic-response`, or the server's own error message.
fn sub_call(s: &Server, method: &str, query: &str) -> Result<serde_json::Value, String> {
    let body = text(request(s, "GET", &sub_url(s, method, query), &[], b"")?)?;
    let mut v: serde_json::Value = serde_json::from_str(&body).map_err(|_| "that address isn't a Subsonic server".to_string())?;
    let r = v["subsonic-response"].take();
    if r["status"] == "ok" {
        Ok(r)
    } else {
        Err(r["error"]["message"].as_str().unwrap_or("the server refused").to_string())
    }
}

/// Artists, then an artist's albums ("ar:<id>"), then an album's songs ("al:<id>").
fn sub_list(s: &Server, id: &str) -> Result<Vec<Entry>, String> {
    let items = |v: &serde_json::Value| v.as_array().cloned().unwrap_or_default();
    let dir = |name: &serde_json::Value, id: String| Entry { name: name.as_str().unwrap_or("?").to_string(), dir: true, id, size: 0 };
    if let Some(a) = id.strip_prefix("ar:") {
        let r = sub_call(s, "getArtist", &format!("&id={a}"))?;
        return Ok(items(&r["artist"]["album"]).iter().map(|al| dir(&al["name"], format!("al:{}", al["id"].as_str().unwrap_or("")))).collect());
    }
    if let Some(a) = id.strip_prefix("al:") {
        let r = sub_call(s, "getAlbum", &format!("&id={a}"))?;
        return Ok(items(&r["album"]["song"])
            .iter()
            .map(|t| {
                // the file's own name on the server when it says, else "07 Title.flac"
                let base = t["path"].as_str().and_then(|p| p.rsplit('/').next()).map(String::from);
                let name = base.unwrap_or_else(|| format!("{:02} {}.{}", t["track"].as_u64().unwrap_or(0), t["title"].as_str().unwrap_or("?"), t["suffix"].as_str().unwrap_or("mp3")));
                Entry { name, dir: false, id: sub_url(s, "download", &format!("&id={}", t["id"].as_str().unwrap_or(""))), size: t["size"].as_u64().unwrap_or(0) }
            })
            .collect());
    }
    let r = sub_call(s, "getArtists", "")?;
    Ok(items(&r["artists"]["index"]).iter().flat_map(|ix| items(&ix["artist"])).map(|ar| dir(&ar["name"], format!("ar:{}", ar["id"].as_str().unwrap_or("")))).collect())
}

/// The `Authorization` header Jellyfin wants: who's asking, and once logged in, the token.
fn jf_header(token: &str) -> String {
    let t = if token.is_empty() { String::new() } else { format!(", Token=\"{token}\"") };
    format!("MediaBrowser Client=\"Snowbeat\", Device=\"Snowbeat\", DeviceId=\"snowbeat\", Version=\"1\"{t}")
}

/// The last Jellyfin login: (address, user, password, token, user id), reused while they're the same.
static JF_LOGIN: std::sync::Mutex<Option<(String, String, String, String, String)>> = std::sync::Mutex::new(None);

/// Logs in (or reuses the last login): the access token and the user's id.
fn jf_login(s: &Server) -> Result<(String, String), String> {
    let base = s.url.trim_end_matches('/');
    if let Some((u, n, p, t, id)) = JF_LOGIN.lock().unwrap().clone()
        && (u.as_str(), n.as_str(), p.as_str()) == (base, s.user.as_str(), s.password.as_str())
    {
        return Ok((t, id));
    }
    let body = serde_json::json!({ "Username": s.user, "Pw": s.password }).to_string();
    let h = jf_header("");
    let res = request(s, "POST", &format!("{base}/Users/AuthenticateByName"), &[("Authorization", &h), ("Content-Type", "application/json")], body.as_bytes())?;
    let v: serde_json::Value = serde_json::from_str(&text(res)?).map_err(|_| "that address isn't a Jellyfin server".to_string())?;
    let (Some(token), Some(id)) = (v["AccessToken"].as_str(), v["User"]["Id"].as_str()) else {
        return Err("that address isn't a Jellyfin server".into());
    };
    *JF_LOGIN.lock().unwrap() = Some((base.into(), s.user.clone(), s.password.clone(), token.into(), id.into()));
    Ok((token.into(), id.into()))
}

/// A Jellyfin API call's `Items`.
fn jf_items(s: &Server, path_query: &str) -> Result<Vec<serde_json::Value>, String> {
    let (token, _) = jf_login(s)?;
    let h = jf_header(&token);
    let res = request(s, "GET", &format!("{}{path_query}", s.url.trim_end_matches('/')), &[("Authorization", &h)], b"");
    if res.is_err() {
        *JF_LOGIN.lock().unwrap() = None; // an expired token logs in again next time
    }
    let v: serde_json::Value = serde_json::from_str(&text(res?)?).map_err(|_| "the server sent something unexpected".to_string())?;
    Ok(v["Items"].as_array().cloned().unwrap_or_default())
}

/// Album artists, then an artist's albums ("ar:<id>"), then an album's songs ("al:<id>").
fn jf_list(s: &Server, id: &str) -> Result<Vec<Entry>, String> {
    let (token, uid) = jf_login(s)?;
    let dir = |v: &serde_json::Value, pre: &str| Entry {
        name: v["Name"].as_str().unwrap_or("?").to_string(),
        dir: true,
        id: format!("{pre}{}", v["Id"].as_str().unwrap_or("")),
        size: 0,
    };
    if let Some(a) = id.strip_prefix("ar:") {
        let q = format!("/Items?userId={uid}&IncludeItemTypes=MusicAlbum&Recursive=true&AlbumArtistIds={a}&SortBy=ProductionYear,SortName");
        return Ok(jf_items(s, &q)?.iter().map(|al| dir(al, "al:")).collect());
    }
    if let Some(a) = id.strip_prefix("al:") {
        let q = format!("/Items?userId={uid}&ParentId={a}&IncludeItemTypes=Audio&Recursive=true&Fields=Path,MediaSources&SortBy=ParentIndexNumber,IndexNumber,SortName");
        return Ok(jf_items(s, &q)?.iter().map(|t| jf_song(s, &token, t)).collect());
    }
    Ok(jf_items(s, &format!("/Artists/AlbumArtists?userId={uid}&SortBy=SortName"))?.iter().map(|ar| dir(ar, "ar:")).collect())
}

/// A song: the file's own name when the server says (admins see paths), else "07 Title.flac"; downloaded as the
/// original file (`static=true`, no transcoding).
fn jf_song(s: &Server, token: &str, t: &serde_json::Value) -> Entry {
    let src = &t["MediaSources"][0];
    let path = src["Path"].as_str().or(t["Path"].as_str()).unwrap_or("");
    let file = path.rsplit(['/', '\\']).next().filter(|f| is_music(f)).map(String::from);
    // the container names the format, sometimes as a list ("mov,mp4,m4a,3gp,3g2,mj2")
    let ext = src["Container"].as_str().or(t["Container"].as_str()).unwrap_or("").split(',').find(|e| crate::EXTENSIONS.contains(e)).unwrap_or("mp3");
    let name = file.unwrap_or_else(|| format!("{:02} {}.{ext}", t["IndexNumber"].as_u64().unwrap_or(0), t["Name"].as_str().unwrap_or("?")));
    let id = t["Id"].as_str().unwrap_or("");
    Entry { name, dir: false, id: format!("{}/Audio/{id}/stream?static=true&api_key={token}", s.url.trim_end_matches('/')), size: src["Size"].as_u64().unwrap_or(0) }
}

/// host, share, and the path inside the share, of an smb:// URL.
fn smb_parts(url: &str) -> Result<(String, String, String), String> {
    let rest = url.strip_prefix("smb://").ok_or("not an smb:// address")?;
    let mut it = rest.splitn(3, '/');
    let host = it.next().filter(|h| !h.is_empty()).ok_or("smb:// needs a computer name")?;
    let share = it.next().filter(|h| !h.is_empty()).ok_or("add the share's name: smb://computer/share")?;
    Ok((host.to_string(), share.to_string(), it.next().unwrap_or("").trim_matches('/').to_string()))
}

// shortcut: a new connection and login for each folder and file; reuse one if copying big folders is slow
fn smb_open(s: &Server, url: &str) -> Result<(crate::smb::Smb, String), String> {
    let (host, share, path) = smb_parts(url)?;
    let mut c = crate::smb::Smb::connect(&host, &s.user, &s.password)?;
    c.tree_connect(&host, &share)?;
    Ok((c, path))
}

fn smb_list(s: &Server, url: &str) -> Result<Vec<Entry>, String> {
    let (mut c, path) = smb_open(s, url)?;
    let base = url.trim_end_matches('/');
    Ok(c.list(&path)?
        .into_iter()
        .filter(|e| e.dir || wanted(&e.name))
        .map(|e| Entry { id: format!("{base}/{}", e.name), name: e.name, dir: e.dir, size: e.size })
        .collect())
}

fn download(s: &Server, url: &str, to: &Path) -> Result<(), String> {
    if s.kind == Kind::Smb {
        let part = to.with_file_name(format!(".part-{}", to.file_name().and_then(|n| n.to_str()).unwrap_or("download")));
        let r = (|| {
            let (mut c, path) = smb_open(s, url)?;
            let mut f = std::fs::File::create(&part).map_err(|e| e.to_string())?;
            c.read_file(&path, &mut f)?;
            f.sync_all().map_err(|e| e.to_string())?;
            std::fs::rename(&part, to).map_err(|e| e.to_string())
        })();
        if r.is_err() {
            let _ = std::fs::remove_file(&part);
        }
        return r.map_err(|e| format!("{}: {e}", to.display()));
    }
    let mut res = request(s, "GET", url, &[], b"")?;
    // Subsonic answers "you may not download" with HTTP 200 and a message, which is not a song
    let kind = res.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
    if s.kind == Kind::Subsonic && (kind.contains("json") || kind.contains("xml")) {
        let v: serde_json::Value = serde_json::from_str(&text(res)?).unwrap_or_default();
        return Err(v["subsonic-response"]["error"]["message"].as_str().unwrap_or("the server refused the download").to_string());
    }
    // keeps the extension: Android only lets apps create files in Music/ that look like music
    let part: PathBuf = to.with_file_name(format!(".part-{}", to.file_name().and_then(|n| n.to_str()).unwrap_or("download")));
    let r = (|| {
        let mut f = std::fs::File::create(&part)?;
        std::io::copy(&mut res.body_mut().as_reader(), &mut f)?;
        f.sync_all()?;
        std::fs::rename(&part, to)
    })();
    r.map_err(|e| {
        let _ = std::fs::remove_file(&part);
        format!("{}: {e}", to.display())
    })
}

/// DLNA media servers on the local network (waits about 3 s).
pub fn discover() -> Vec<Server> {
    let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else { return Vec::new() };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(300)));
    let msg = b"M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: urn:schemas-upnp-org:device:MediaServer:1\r\n\r\n";
    let mut locations: Vec<String> = Vec::new();
    let t0 = Instant::now();
    let mut buf = [0u8; 2048];
    let mut sent = 0;
    while t0.elapsed() < Duration::from_secs(3) {
        if sent < 2 && t0.elapsed() >= Duration::from_millis(sent * 1000) {
            let _ = sock.send_to(msg, (Ipv4Addr::new(239, 255, 255, 250), 1900));
            sent += 1;
        }
        let Ok((n, _)) = sock.recv_from(&mut buf) else { continue };
        let reply = String::from_utf8_lossy(&buf[..n]);
        if let Some(loc) = reply.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("LOCATION")).map(|(_, v)| v.trim().to_string()))
            && !locations.contains(&loc)
        {
            locations.push(loc);
        }
    }
    locations.iter().filter_map(|loc| describe(loc)).collect()
}

/// A media server's name and browse address, from its description.
fn describe(location: &str) -> Option<Server> {
    let mut res = crate::net::agent().get(location).call().ok()?;
    let xml = res.body_mut().with_config().limit(1 << 20).read_to_string().ok()?;
    let doc = roxmltree::Document::parse(&xml).ok()?;
    let name = doc.descendants().find(|n| n.tag_name().name() == "friendlyName").and_then(|n| n.text())?.trim().to_string();
    let service = doc.descendants().find(|n| n.tag_name().name() == "service" && n.descendants().any(|c| c.tag_name().name() == "serviceType" && c.text().is_some_and(|t| t.contains(":ContentDirectory:"))))?;
    let control = service.descendants().find(|n| n.tag_name().name() == "controlURL").and_then(|n| n.text())?.trim();
    let base = doc.descendants().find(|n| n.tag_name().name() == "URLBase").and_then(|n| n.text()).map(|b| b.trim().trim_end_matches('/').to_string());
    let url = match base {
        Some(b) if !control.contains("://") => format!("{b}{}{control}", if control.starts_with('/') { "" } else { "/" }),
        _ => absolute(location, control),
    };
    Some(Server { name, kind: Kind::Dlna, url, user: String::new(), password: String::new() })
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::share;

    /// Our own share server is the other end: copy a folder from it over WebDAV and over DLNA.
    #[test]
    fn copies_from_webdav_and_dlna() {
        let base = std::env::temp_dir().join(format!("snowbeat-netshare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(src.join("Band/Album & Co")).unwrap();
        std::fs::write(src.join("Band/Album & Co/01 One.mp3"), vec![7u8; 5000]).unwrap();
        std::fs::write(src.join("Band/Album & Co/cover.jpg"), b"jpg").unwrap();
        std::fs::write(src.join("Band/Album & Co/notes.exe"), b"no").unwrap();
        let sh = share::start(share::Config { root: src.clone(), port: 0, write: false, password: String::new(), name: "T".into() }).unwrap();
        let stop = AtomicBool::new(false);

        let dav = Server { name: "T".into(), kind: Kind::Dav, url: format!("http://127.0.0.1:{}/", sh.port()), user: String::new(), password: String::new() };
        let top = list(&dav, "").unwrap();
        assert_eq!(top.len(), 1);
        assert!(top[0].dir && top[0].name == "Band");
        let n = copy_folder(&dav, &top[0].id, &base.join("dav/Band"), &|_| {}, &stop).unwrap();
        assert_eq!(n, Copied { files: 2, kept: 0 }, "the song and its cover, not the .exe");
        assert_eq!(std::fs::read(base.join("dav/Band/Album & Co/01 One.mp3")).unwrap().len(), 5000);
        assert_eq!(copy_folder(&dav, &top[0].id, &base.join("dav/Band"), &|_| {}, &stop).unwrap(), Copied::default(), "already there");
        // another song of that name is left alone
        std::fs::write(base.join("dav/Band/Album & Co/01 One.mp3"), b"mine").unwrap();
        assert_eq!(copy_folder(&dav, &top[0].id, &base.join("dav/Band"), &|_| {}, &stop).unwrap(), Copied { files: 0, kept: 1 });
        assert_eq!(std::fs::read(base.join("dav/Band/Album & Co/01 One.mp3")).unwrap(), b"mine");

        let dlna = describe(&format!("http://127.0.0.1:{}/dlna/desc.xml", sh.port())).unwrap();
        assert_eq!((dlna.name.as_str(), dlna.kind.clone()), ("T", Kind::Dlna));
        let top = list(&dlna, "").unwrap();
        assert!(top[0].dir && top[0].name == "Band");
        let n = copy_folder(&dlna, &top[0].id, &base.join("dlna/Band"), &|_| {}, &stop).unwrap();
        assert_eq!(n.files, 1, "DLNA lists music only");
        assert_eq!(std::fs::read(base.join("dlna/Band/Album & Co/01 One.mp3")).unwrap().len(), 5000);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn songs_of_one_name_get_numbers() {
        let mut v: Vec<Entry> = ["01 Intro.flac", "01 intro.flac", "01 Intro (2).flac", "02.flac"].map(|n| Entry { name: n.into(), dir: false, id: String::new(), size: 1 }).into();
        number_doubles(&mut v);
        let names: std::collections::HashSet<String> = v.iter().map(|e| e.name.to_lowercase()).collect();
        assert_eq!(names.len(), 4, "{names:?}");
        assert_eq!((v[0].name.as_str(), v[3].name.as_str()), ("01 Intro.flac", "02.flac"));
        // two albums of one name are two folders
        let mut v: Vec<Entry> = ["Vol. 1", "Vol. 1"].map(|n| Entry { name: n.into(), dir: true, id: String::new(), size: 0 }).into();
        number_doubles(&mut v);
        assert_eq!(v[1].name, "Vol. 1 (2)");
    }

    /// A Subsonic server that refuses a download says so in JSON with HTTP 200: an error, and no file.
    #[test]
    fn a_subsonic_refusal_is_not_saved_as_a_song() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let t = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let _ = c.read(&mut [0u8; 4096]);
            let body = r#"{"subsonic-response":{"status":"failed","error":{"code":50,"message":"not allowed"}}}"#;
            write!(c, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        let to = std::env::temp_dir().join(format!("snowbeat-refused-{}.flac", std::process::id()));
        let s = Server { name: "T".into(), kind: Kind::Subsonic, url: url.clone(), user: "u".into(), password: "p".into() };
        assert_eq!(download(&s, &url, &to).unwrap_err(), "not allowed");
        assert!(!to.exists());
        t.join().unwrap();
    }

    /// Finds the media servers on this network and lists the first's top folder.
    #[test]
    #[ignore]
    fn live_discover() {
        let servers = discover();
        for s in &servers {
            println!("{} at {}", s.name, s.url);
        }
        let s = servers.first().expect("a media server on the network");
        for e in list(s, "").unwrap().iter().take(5) {
            println!("  {} {}", if e.dir { "dir " } else { "file" }, e.name);
        }
    }

    /// Navidrome's public demo (demo/demo): browse artist → album → songs, copy one song.
    #[test]
    #[ignore]
    fn live_subsonic_demo() {
        let s = Server { name: "demo".into(), kind: Kind::Subsonic, url: "https://demo.navidrome.org".into(), user: "demo".into(), password: "demo".into() };
        let bad = Server { password: "wrong".into(), ..s.clone() };
        println!("wrong password: {:?}", list(&bad, "").map(|v| v.len()));
        let artists = list(&s, "").unwrap();
        println!("{} artists, first {:?}", artists.len(), artists.first().map(|a| &a.name));
        let albums = list(&s, &artists[0].id).unwrap();
        println!("albums of {}: {:?}", artists[0].name, albums.iter().map(|a| &a.name).collect::<Vec<_>>());
        let songs = list(&s, &albums[0].id).unwrap();
        println!("songs: {:?}", songs.iter().map(|t| (&t.name, t.size)).collect::<Vec<_>>());
        let dir = std::env::temp_dir().join("snowbeat-subsonic-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t = songs.iter().min_by_key(|t| t.size).unwrap();
        download(&s, &t.id, &dir.join(safe_name(&t.name))).unwrap();
        let got = std::fs::metadata(dir.join(safe_name(&t.name))).unwrap().len();
        println!("downloaded {} bytes (server said {})", got, t.size);
        assert_eq!(got, t.size);
        let d = crate::decode::Decoder::open(&dir.join(safe_name(&t.name))).unwrap();
        println!("decodes at {} Hz", d.rate);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Jellyfin's public demo (demo, no password): browse artist → album → songs, copy the smallest song.
    #[test]
    #[ignore]
    fn live_jellyfin_demo() {
        let s = Server { name: "demo".into(), kind: Kind::Jellyfin, url: "https://demo.jellyfin.org/stable".into(), user: "demo".into(), password: String::new() };
        let bad = Server { user: "nobody-here".into(), password: "wrong".into(), ..s.clone() };
        println!("wrong login: {:?}", list(&bad, "").map(|v| v.len()));
        let artists = list(&s, "").unwrap();
        println!("{} artists, first {:?}", artists.len(), artists.first().map(|a| &a.name));
        let (albums, artist) = artists.iter().find_map(|a| list(&s, &a.id).ok().filter(|v| !v.is_empty()).map(|v| (v, a))).expect("an artist with albums");
        println!("albums of {}: {:?}", artist.name, albums.iter().map(|a| &a.name).collect::<Vec<_>>());
        let songs = list(&s, &albums[0].id).unwrap();
        println!("songs: {:?}", songs.iter().map(|t| (&t.name, t.size)).collect::<Vec<_>>());
        let dir = std::env::temp_dir().join("snowbeat-jellyfin-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t = songs.iter().min_by_key(|t| t.size).unwrap();
        download(&s, &t.id, &dir.join(safe_name(&t.name))).unwrap();
        let got = std::fs::metadata(dir.join(safe_name(&t.name))).unwrap().len();
        println!("downloaded {} bytes (server said {})", got, t.size);
        assert!(got > 0 && (t.size == 0 || got == t.size));
        let d = crate::decode::Decoder::open(&dir.join(safe_name(&t.name))).unwrap();
        println!("decodes at {} Hz", d.rate);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn smb_addresses() {
        assert_eq!(smb_parts("smb://nas/Music/Rock/AC DC").unwrap(), ("nas".into(), "Music".into(), "Rock/AC DC".into()));
        assert_eq!(smb_parts("smb://192.168.0.5:4450/share/").unwrap(), ("192.168.0.5:4450".into(), "share".into(), String::new()));
        assert!(smb_parts("smb://nas").unwrap_err().contains("share"));
    }
}
