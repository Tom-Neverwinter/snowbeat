//! Last.fm (optional, off by default): scrobbles queued offline and sent when there's signal, and 👍 as "love".
//! The user's own API key and secret (free from last.fm/api/account/create); the password is only sent once, to
//! get a session key, and never stored.

use md5::{Digest, Md5};

pub const API: &str = "https://ws.audioscrobbler.com/2.0/";

/// API key, shared secret and session key.
#[derive(Clone, Debug, Default)]
pub struct Creds {
    pub key: String,
    pub secret: String,
    pub session: String,
}

/// Something waiting to be sent: a scrobble, or a love/unlove.
#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub id: i64,
    /// "scrobble", "love" or "unlove".
    pub kind: String,
    pub artist: String,
    pub title: String,
    pub album: String,
    /// When it started playing (unix seconds).
    pub at: i64,
    pub dur_s: i64,
}

/// Last.fm's request signature: every parameter but `format`, sorted by name, names and values run together, the
/// secret on the end, MD5 in hex.
pub fn sign(params: &[(String, String)], secret: &str) -> String {
    let mut p: Vec<&(String, String)> = params.iter().filter(|(k, _)| k != "format" && k != "callback").collect();
    p.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h = Md5::new();
    for (k, v) in p {
        h.update(k.as_bytes());
        h.update(v.as_bytes());
    }
    h.update(secret.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// A signed POST; the answer's text, or Last.fm's error message.
/// Why a call failed; `refused`: Last.fm won't ever take this one (a song it doesn't know, a wrong time), so asking
/// again is no use.
struct Failed {
    msg: String,
    refused: bool,
}

impl From<String> for Failed {
    fn from(msg: String) -> Self {
        Self { msg, refused: false }
    }
}

impl From<Failed> for String {
    fn from(f: Failed) -> Self {
        f.msg
    }
}

fn call(base: &str, mut params: Vec<(String, String)>, secret: &str) -> Result<String, Failed> {
    let sig = sign(&params, secret);
    params.push(("api_sig".into(), sig));
    params.push(("format".into(), "json".into()));
    let mut res = crate::net::agent()
        .post(base)
        .send_form(params.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .map_err(|e| crate::net::error_text(&e))?;
    let status = res.status().as_u16();
    let body = res.body_mut().with_config().limit(1 << 20).read_to_string().map_err(|e| crate::net::error_text(&e))?;
    if let Some(msg) = json_str(&body, "message").filter(|_| body.contains("\"error\"")) {
        let code = serde_json::from_str::<serde_json::Value>(&body).ok().and_then(|v| v["error"].as_i64());
        // 6: invalid parameters, 7: invalid resource
        return Err(Failed { msg, refused: matches!(code, Some(6 | 7)) });
    }
    if status >= 400 {
        return Err(format!("HTTP {status}").into());
    }
    Ok(body)
}

fn p(k: &str, v: impl Into<String>) -> (String, String) {
    (k.to_string(), v.into())
}

/// Logs in once: the session key to keep (the password isn't kept).
pub fn mobile_session(base: &str, key: &str, secret: &str, user: &str, password: &str) -> Result<String, String> {
    let body = call(base, vec![p("method", "auth.getMobileSession"), p("username", user), p("password", password), p("api_key", key)], secret)?;
    json_str(&body, "key").ok_or_else(|| "no session in Last.fm's answer".into())
}

/// Up to 50 scrobbles in one request. One that Last.fm refuses is given up, or all later ones would wait behind it.
pub fn scrobble(base: &str, c: &Creds, items: &[Pending]) -> Result<(), String> {
    let mut params = vec![p("method", "track.scrobble"), p("api_key", &c.key), p("sk", &c.session)];
    for (i, t) in items.iter().take(50).enumerate() {
        params.push(p(&format!("artist[{i}]"), &t.artist));
        params.push(p(&format!("track[{i}]"), &t.title));
        params.push(p(&format!("timestamp[{i}]"), t.at.to_string()));
        if !t.album.is_empty() {
            params.push(p(&format!("album[{i}]"), &t.album));
        }
        if t.dur_s > 0 {
            params.push(p(&format!("duration[{i}]"), t.dur_s.to_string()));
        }
    }
    match call(base, params, &c.secret) {
        Err(f) if f.refused && items.len() > 1 => items.iter().take(50).try_for_each(|t| scrobble(base, c, std::slice::from_ref(t))),
        r => given_up(r),
    }
}

fn given_up(r: Result<String, Failed>) -> Result<(), String> {
    match r {
        Err(f) if f.refused => {
            player_decode::log(&format!("Last.fm refused one: {}", f.msg));
            Ok(())
        }
        r => Ok(r.map(|_| ())?),
    }
}

/// track.love, or track.unlove with `on` false.
pub fn love(base: &str, c: &Creds, artist: &str, title: &str, on: bool) -> Result<(), String> {
    let method = if on { "track.love" } else { "track.unlove" };
    given_up(call(base, vec![p("method", method), p("artist", artist), p("track", title), p("api_key", &c.key), p("sk", &c.session)], &c.secret))
}

/// A song's top tags on Last.fm, most-used first (only the API key is needed).
pub fn top_tags(base: &str, key: &str, artist: &str, title: &str) -> Result<Vec<String>, String> {
    let mut res = crate::net::agent()
        .get(base)
        .query_pairs([("method", "track.gettoptags"), ("artist", artist), ("track", title), ("autocorrect", "1"), ("api_key", key), ("format", "json")])
        .call()
        .map_err(|e| crate::net::error_text(&e))?;
    let body = res.body_mut().with_config().limit(1 << 20).read_to_string().map_err(|e| crate::net::error_text(&e))?;
    if body.contains("\"error\"") {
        // "Track not found" is an answer, not a failure: no tags
        return if body.contains("\"error\":6") { Ok(Vec::new()) } else { Err(json_str(&body, "message").unwrap_or_else(|| "error".into())) };
    }
    Ok(tag_names(&body))
}

/// An album's cover from Last.fm (the largest size), or None when it has none. Only the API key is needed.
pub fn album_cover(base: &str, key: &str, artist: &str, album: &str) -> Result<Option<Vec<u8>>, String> {
    let mut res = crate::net::agent()
        .get(base)
        .query_pairs([("method", "album.getinfo"), ("artist", artist), ("album", album), ("autocorrect", "1"), ("api_key", key), ("format", "json")])
        .call()
        .map_err(|e| crate::net::error_text(&e))?;
    let body = res.body_mut().with_config().limit(1 << 20).read_to_string().map_err(|e| crate::net::error_text(&e))?;
    if body.contains("\"error\"") {
        return if body.contains("\"error\":6") { Ok(None) } else { Err(json_str(&body, "message").unwrap_or_else(|| "error".into())) };
    }
    let Some(url) = largest_image(&body) else { return Ok(None) };
    let mut img = crate::net::agent().get(&url).call().map_err(|e| crate::net::error_text(&e))?;
    let bytes = img.body_mut().with_config().limit(10 << 20).read_to_vec().map_err(|e| crate::net::error_text(&e))?;
    Ok(Some(bytes))
}

/// An artist's short biography from Last.fm, as plain text (None when it has none). Only the API key is needed.
pub fn artist_bio(base: &str, key: &str, artist: &str) -> Result<Option<String>, String> {
    let mut res = crate::net::agent()
        .get(base)
        .query_pairs([("method", "artist.getinfo"), ("artist", artist), ("autocorrect", "1"), ("api_key", key), ("format", "json")])
        .call()
        .map_err(|e| crate::net::error_text(&e))?;
    let body = res.body_mut().with_config().limit(1 << 20).read_to_string().map_err(|e| crate::net::error_text(&e))?;
    if body.contains("\"error\"") {
        return if body.contains("\"error\":6") { Ok(None) } else { Err(json_str(&body, "message").unwrap_or_else(|| "error".into())) };
    }
    Ok(json_str(&body, "summary").map(|s| plain_text(&s)).filter(|s| !s.is_empty()))
}

/// Last.fm's bio HTML as text: tags and the trailing "Read more on Last.fm" link dropped.
fn plain_text(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    let cut = html.find("<a href=\"https://www.last.fm").unwrap_or(html.len());
    for c in html[..cut].chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&amp;", "&").replace("&quot;", "\"").replace("&#39;", "'").trim().to_string()
}

/// The last (largest) non-empty image URL in an album.getinfo answer.
fn largest_image(body: &str) -> Option<String> {
    let mut best = None;
    let mut rest = body;
    while let Some(i) = rest.find("\"#text\":\"") {
        if let Some(v) = json_str(&rest[i..], "#text").filter(|v| v.starts_with("http")) {
            best = Some(v);
        }
        rest = &rest[i + 9..];
    }
    best
}

/// Every tag's "name" in a gettoptags answer, in order (the track's own name sits under "@attr" as "track").
fn tag_names(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(i) = rest.find("\"name\":\"") {
        let Some(v) = json_str(&rest[i..], "name") else { break };
        out.push(v);
        rest = &rest[i + 8..];
    }
    out
}

/// A string value from a small JSON answer (`"key":"value"`), with the usual escapes undone.
pub(crate) fn json_str(body: &str, key: &str) -> Option<String> {
    let start = body.find(&format!("\"{key}\":\""))? + key.len() + 4;
    let mut out = String::new();
    let mut chars = body[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?).unwrap_or('?'));
                }
                o => out.push(o),
            },
            c => out.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    #[test]
    fn signs_like_last_fm() {
        let params = vec![p("username", "user"), p("method", "auth.getMobileSession"), p("password", "pw"), p("api_key", "K"), p("format", "json")];
        assert_eq!(sign(&params, "SECRET"), "ffdd1057e0c1901e55d8b1c7594a53f6");
    }

    #[test]
    fn bio_is_plain_text() {
        let html = "Band is a <b>band</b> from Leeds &amp; York. <a href=\"https://www.last.fm/music/Band\">Read more on Last.fm</a>";
        assert_eq!(plain_text(html), "Band is a band from Leeds & York.");
        assert_eq!(plain_text(" <a href=\"https://www.last.fm/music/X\">Read more on Last.fm</a>"), "");
    }

    #[test]
    fn picks_the_largest_cover() {
        let body = r##"{"album":{"name":"A","image":[{"size":"small","#text":"https://x/34s/a.png"},{"size":"mega","#text":"https://x/300x300/a.png"},{"size":"","#text":""}],"tracks":{}}}"##;
        assert_eq!(largest_image(body).as_deref(), Some("https://x/300x300/a.png"));
        assert_eq!(largest_image(r##"{"album":{"image":[{"size":"small","#text":""}]}}"##), None);
    }

    #[test]
    fn reads_tag_names_in_order() {
        let body = r#"{"toptags":{"tag":[{"count":100,"name":"christmas","url":"u"},{"count":40,"name":"pop","url":"v"}],"@attr":{"artist":"A","track":"T"}}}"#;
        assert_eq!(tag_names(body), ["christmas", "pop"]);
    }

    #[test]
    fn reads_json_strings() {
        assert_eq!(json_str(r#"{"session":{"name":"u","key":"abc\"dA","subscriber":0}}"#, "key").as_deref(), Some("abc\"dA"));
        assert_eq!(json_str("{}", "key"), None);
    }

    /// A one-shot HTTP server on localhost: answers `reply` and hands back the request body.
    fn serve(reply: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/2.0/", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut len = 0;
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            let mut s = s;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
            String::from_utf8(body).unwrap()
        });
        (url, h)
    }

    #[test]
    fn logs_in_and_scrobbles_over_http() {
        let (url, h) = serve(r#"{"session":{"name":"me","key":"SESSION1","subscriber":0}}"#);
        assert_eq!(mobile_session(&url, "K", "S", "me", "p@ss").unwrap(), "SESSION1");
        let sent = h.join().unwrap();
        assert!(sent.contains("method=auth.getMobileSession") && sent.contains("password=p%40ss") && sent.contains("api_sig="), "{sent}");

        let (url, h) = serve(r#"{"scrobbles":{"@attr":{"accepted":1,"ignored":0}}}"#);
        let c = Creds { key: "K".into(), secret: "S".into(), session: "SESSION1".into() };
        let t = Pending { id: 1, kind: "scrobble".into(), artist: "A & B".into(), title: "Song".into(), album: String::new(), at: 1_700_000_000, dur_s: 200 };
        scrobble(&url, &c, &[t]).unwrap();
        let sent = h.join().unwrap();
        assert!(sent.contains("artist%5B0%5D=A+%26+B") || sent.contains("artist%5B0%5D=A%20%26%20B"), "{sent}");
        assert!(sent.contains("timestamp%5B0%5D=1700000000") && sent.contains("sk=SESSION1") && !sent.contains("album"), "{sent}");

        let (url, h) = serve(r#"{"error":9,"message":"Invalid session key - Please re-authenticate"}"#);
        assert_eq!(love(&url, &c, "A", "B", true).unwrap_err(), "Invalid session key - Please re-authenticate");
        h.join().unwrap();

        // a song Last.fm doesn't know is given up, so what's queued behind it still goes out
        let (url, h) = serve(r#"{"error":6,"message":"Track not found"}"#);
        love(&url, &c, "A", "B", true).unwrap();
        h.join().unwrap();
    }
}
