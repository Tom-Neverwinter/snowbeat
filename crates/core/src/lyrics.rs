//! Lyrics: a `.lrc` file next to the song, else the lyrics tag inside it; LRC timestamps make them synced.

use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// When the line starts, for synced lyrics.
    pub at_ms: Option<u64>,
    pub text: String,
    /// Enhanced LRC word timings (`<00:12.30>word`): each word's start and its byte range end in `text`.
    pub words: Vec<(u64, usize)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lyrics {
    pub lines: Vec<Line>,
    pub synced: bool,
}

impl Lyrics {
    /// LRC (`[01:02.50]text`, several stamps per line, `[offset:+250]`, metadata tags dropped) or plain text.
    pub fn parse(text: &str) -> Lyrics {
        let text = text.trim_start_matches('\u{feff}');
        let mut offset: i64 = 0;
        let mut timed = Vec::new();
        let mut plain = Vec::new();
        for raw in text.lines() {
            let mut rest = raw.trim();
            let mut stamps = Vec::new();
            let mut meta = false;
            while let Some(inner) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
                let (tag, after) = inner;
                if let Some(ms) = parse_stamp(tag) {
                    stamps.push(ms);
                } else if let Some((k, v)) = tag.split_once(':') {
                    meta = true;
                    if k.trim().eq_ignore_ascii_case("offset") {
                        offset = v.trim().parse().unwrap_or(0);
                    }
                } else {
                    break;
                }
                rest = after;
            }
            if stamps.is_empty() {
                if !meta {
                    plain.push(raw.trim_end().to_string());
                }
                continue;
            }
            for ms in stamps {
                timed.push((ms, rest.trim().to_string()));
            }
        }
        if timed.is_empty() {
            while plain.last().is_some_and(|l| l.is_empty()) {
                plain.pop();
            }
            let start = plain.iter().position(|l| !l.is_empty()).unwrap_or(plain.len());
            return Lyrics {
                lines: plain[start..].iter().map(|t| Line { at_ms: None, text: t.clone(), words: Vec::new() }).collect(),
                synced: false,
            };
        }
        timed.sort_by_key(|t| t.0);
        // LRC's offset: positive shows the lines earlier
        let shift = |ms: u64| (ms as i64 - offset).max(0) as u64;
        let lines = timed
            .into_iter()
            .map(|(ms, raw)| {
                let (text, words) = word_stamps(&raw);
                Line { at_ms: Some(shift(ms)), text, words: words.into_iter().map(|(at, end)| (shift(at), end)).collect() }
            })
            .collect();
        Lyrics { lines, synced: true }
    }

    /// How much of line `i` has been sung at `pos_ms`, as a byte length of its text (word-synced lyrics only).
    pub fn sung_len(&self, i: usize, pos_ms: u64) -> Option<usize> {
        let words = &self.lines.get(i)?.words;
        if words.is_empty() {
            return None;
        }
        Some(words.iter().take_while(|w| w.0 <= pos_ms).last().map_or(0, |w| w.1))
    }

    /// The line being sung at `pos_ms`, for synced lyrics.
    pub fn current(&self, pos_ms: u64) -> Option<usize> {
        if !self.synced {
            return None;
        }
        self.lines.iter().rposition(|l| l.at_ms.is_some_and(|at| at <= pos_ms))
    }

    /// The song's lyrics: `song.lrc` beside it first, then the tags.
    pub fn load(song: &Path) -> Option<Lyrics> {
        Some(Lyrics::parse(&raw_text(song)?)).filter(|l| !l.lines.is_empty())
    }
}

/// `song.<ext>` beside the song. None for one song out of a file with many (a CUE sheet, NSF, GBS): the file beside it
/// would be the same one for all of them.
pub fn beside(song: &Path, ext: &str) -> Option<std::path::PathBuf> {
    (player_decode::cue::split(song).is_none() && player_decode::codecs::split_song(song).is_none()).then(|| song.with_extension(ext))
}

/// The lyrics as written (LRC or plain): `song.lrc` or `song.ttml` beside the song, else synced ID3 lyrics
/// (SYLT), else its tags. TTML and SYLT come back as LRC.
pub fn raw_text(song: &Path) -> Option<String> {
    beside(song, "lrc")
        .and_then(|p| std::fs::read(p).ok())
        .map(|b| String::from_utf8(b.clone()).unwrap_or_else(|_| b.iter().map(|&c| c as char).collect()))
        .or_else(|| ttml_to_lrc(&std::fs::read_to_string(beside(song, "ttml")?).ok()?))
        .or_else(|| sylt(song))
        .or_else(|| crate::decode::embedded_lyrics(song))
}

/// Sync editor: the first line that has text and no `[…]` tag yet gets `[mm:ss.xxx]` at `ms`. None: all are stamped.
pub fn stamp_next_line(text: &str, ms: u64) -> Option<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let next = lines.iter().position(|l| !l.trim().is_empty() && !l.trim_start().starts_with('['))?;
    lines[next] = format!("[{}]{}", lrc_stamp(ms), lines[next].trim_start());
    Some(lines.join("\n"))
}

/// Sync editor: takes the time stamp off the last stamped line (to redo it). None: no line has one.
pub fn unstamp_last_line(text: &str) -> Option<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let stamped = |l: &str| l.strip_prefix('[').and_then(|r| r.split_once(']')).is_some_and(|(t, _)| parse_stamp(t).is_some());
    let last = lines.iter().rposition(|l| stamped(l))?;
    lines[last] = lines[last].split_once(']').map(|(_, rest)| rest.to_string()).unwrap_or_default();
    Some(lines.join("\n"))
}

fn lrc_stamp(ms: u64) -> String {
    format!("{:02}:{:02}.{:03}", ms / 60_000, ms / 1000 % 60, ms % 1000)
}

/// TTML lyrics (`<p begin="…">`, with `<span begin="…">` for words) as LRC.
fn ttml_to_lrc(xml: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let begin = |n: roxmltree::Node| n.attribute("begin").and_then(ttml_time);
    let mut out = String::new();
    for p in doc.descendants().filter(|n| n.has_tag_name("p")) {
        let Some(at) = begin(p) else { continue };
        out += &format!("[{}]", lrc_stamp(at));
        for c in p.children() {
            let text: String = c.descendants().filter(|d| d.is_text()).filter_map(|d| d.text()).collect();
            match begin(c).filter(|_| c.has_tag_name("span")) {
                Some(w) => out += &format!("<{}>{}", lrc_stamp(w), text),
                None => out += &text.replace(['\n', '\r'], " "),
            }
        }
        out.push('\n');
    }
    Some(out).filter(|o| !o.is_empty())
}

/// TTML clock times: `hh:mm:ss.fff`, `mm:ss.fff`, `ss.fff`, or offsets `12.5s` / `1500ms`.
fn ttml_time(t: &str) -> Option<u64> {
    let t = t.trim();
    if let Some(ms) = t.strip_suffix("ms") {
        return ms.parse::<f64>().ok().map(|v| v as u64);
    }
    if let Some(s) = t.strip_suffix('s') {
        return s.parse::<f64>().ok().map(|v| (v * 1000.0).round() as u64);
    }
    let mut secs = 0.0;
    for part in t.split(':') {
        secs = secs * 60.0 + part.parse::<f64>().ok()?;
    }
    Some((secs * 1000.0).round() as u64)
}

/// An ID3v2.3/2.4 `SYLT` frame (millisecond stamps) as LRC. Entries that start with a line break begin a
/// line and the rest are its words; with no line breaks at all, every entry is a line.
// shortcut: no unsynchronised or compressed tags, and no MPEG-frame stamps; add them if real files need them
fn sylt(song: &Path) -> Option<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(song).ok()?;
    let mut head = [0u8; 10];
    f.read_exact(&mut head).ok()?;
    if &head[..3] != b"ID3" || !(3..=4).contains(&head[3]) || head[5] & 0x80 != 0 {
        return None;
    }
    let len = crate::codecs::synchsafe_u32(&head[6..10]) as usize;
    let mut tag = vec![0u8; len];
    f.read_exact(&mut tag).ok()?;
    let mut pos = 0;
    while pos + 10 <= tag.len() && tag[pos] != 0 {
        let raw = tag[pos + 4..pos + 8].try_into().unwrap();
        let size = if head[3] == 4 { crate::codecs::synchsafe_u32(&tag[pos + 4..pos + 8]) as usize } else { u32::from_be_bytes(raw) as usize };
        let body = tag.get(pos + 10..pos + 10 + size)?;
        if &tag[pos..pos + 4] == b"SYLT" && body.len() > 6 && body[4] == 2 {
            return sylt_to_lrc(body);
        }
        pos += 10 + size;
    }
    None
}

/// The body of a SYLT frame: encoding, language, stamp format, content type, descriptor, then (text, u32 ms)...
fn sylt_to_lrc(body: &[u8]) -> Option<String> {
    let enc = body[0];
    let wide = enc == 1 || enc == 2;
    // one string up to its terminator, and the bytes after it
    let take = |b: &[u8]| -> (String, usize) {
        let end = if wide { (0..b.len() / 2).map(|i| i * 2).find(|&i| b[i] == 0 && b[i + 1] == 0) } else { b.iter().position(|&c| c == 0) };
        let end = end.unwrap_or(b.len());
        let s = &b[..end];
        let text = match enc {
            0 => s.iter().map(|&c| c as char).collect(),
            3 => String::from_utf8_lossy(s).into_owned(),
            _ => {
                let be = enc == 2 || s.starts_with(&[0xFE, 0xFF]);
                let units: Vec<u16> = s.chunks_exact(2).map(|c| if be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) }).collect();
                String::from_utf16_lossy(&units).trim_start_matches('\u{feff}').to_string()
            }
        };
        (text, (end + if wide { 2 } else { 1 }).min(b.len()))
    };
    let mut rest = &body[6..];
    rest = &rest[take(rest).1..]; // the descriptor
    let mut entries = Vec::new();
    while !rest.is_empty() {
        let (text, n) = take(rest);
        let Some(ms) = rest.get(n..n + 4) else { break };
        entries.push((text, u32::from_be_bytes(ms.try_into().unwrap()) as u64));
        rest = &rest[n + 4..];
    }
    let stamp = lrc_stamp;
    let breaks = entries.iter().any(|(t, _)| t.contains(['\n', '\r']));
    let mut out = String::new();
    for (i, (text, ms)) in entries.iter().enumerate() {
        let word = text.trim_start_matches(['\n', '\r']);
        if !breaks {
            out += &format!("[{}]{}\n", stamp(*ms), word.trim());
        } else {
            if i == 0 || word.len() != text.len() {
                out += &format!("\n[{}]", stamp(*ms));
            }
            out += &format!("<{}>{}", stamp(*ms), word);
        }
    }
    Some(out).filter(|o| !o.trim().is_empty())
}

/// Removes `<mm:ss.xx>` word stamps from a line: the plain text, and each stamped word's (start, end byte in text).
fn word_stamps(raw: &str) -> (String, Vec<(u64, usize)>) {
    let mut text = String::new();
    let mut starts: Vec<(u64, usize)> = Vec::new(); // (time, start byte)
    let mut rest = raw;
    while let Some(i) = rest.find('<') {
        let Some(j) = rest[i..].find('>') else { break };
        match parse_stamp(&rest[i + 1..i + j]) {
            Some(ms) => {
                text.push_str(&rest[..i]);
                starts.push((ms, text.len()));
            }
            None => text.push_str(&rest[..i + j + 1]),
        }
        rest = &rest[i + j + 1..];
    }
    text.push_str(rest);
    // a word runs to the next stamp; a stamp at the very end only marks when the last word ends
    let mut words = Vec::new();
    for (k, &(ms, start)) in starts.iter().enumerate() {
        let end = starts.get(k + 1).map_or(text.len(), |n| n.1);
        if end > start {
            words.push((ms, end));
        }
    }
    let trimmed = text.trim_end().len();
    let lead = text.len() - text.trim_start().len();
    let words = words.into_iter().map(|(ms, end)| (ms, end.min(trimmed).saturating_sub(lead))).collect();
    (text.trim().to_string(), words)
}

/// `mm:ss`, `mm:ss.xx` or `mm:ss.xxx` in milliseconds.
fn parse_stamp(s: &str) -> Option<u64> {
    let (m, rest) = s.split_once(':')?;
    let m: u64 = m.trim().parse().ok()?;
    let (sec, frac) = rest.split_once(['.', ':']).unwrap_or((rest, ""));
    let sec: u64 = sec.trim().parse().ok()?;
    if sec >= 60 || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let frac_ms = match frac.len() {
        0 => 0,
        1 => frac.parse::<u64>().ok()? * 100,
        2 => frac.parse::<u64>().ok()? * 10,
        _ => frac[..3].parse::<u64>().ok()?,
    };
    Some(m * 60_000 + sec * 1000 + frac_ms)
}

/// LRCLIB's address (lrclib.net: free, no key or account).
pub const LRCLIB: &str = "https://lrclib.net";

/// Looks a song up on LRCLIB (`base` is [`LRCLIB`], or a test server): synced lyrics if it has them, else plain ones;
/// `Ok(None)` when it doesn't know the song. An exact match (with the length) first, then a search.
pub fn lrclib(base: &str, artist: &str, title: &str, album: &str, dur_ms: u64) -> Result<Option<String>, String> {
    let secs = (dur_ms / 1000).to_string();
    let get = |path: &str, q: &[(&str, &str)]| -> Result<Option<String>, String> {
        let mut res = crate::net::agent().get(format!("{base}{path}")).query_pairs(q.iter().copied()).call().map_err(|e| crate::net::error_text(&e))?;
        match res.status().as_u16() {
            404 => Ok(None),
            200 => res.body_mut().with_config().limit(4 << 20).read_to_string().map(Some).map_err(|e| crate::net::error_text(&e)),
            c => Err(format!("HTTP {c}")),
        }
    };
    let mut exact = vec![("artist_name", artist), ("track_name", title), ("duration", secs.as_str())];
    if !album.is_empty() {
        exact.push(("album_name", album));
    }
    if let Some(text) = get("/api/get", &exact)?.as_deref().and_then(lrclib_pick) {
        return Ok(Some(text));
    }
    Ok(get("/api/search", &[("artist_name", artist), ("track_name", title)])?.as_deref().and_then(lrclib_pick))
}

/// The lyrics in an LRCLIB answer (one record, or a search's list: the first synced one, else the first plain one).
fn lrclib_pick(body: &str) -> Option<String> {
    let s = crate::lastfm::json_str(body, "syncedLyrics").or_else(|| crate::lastfm::json_str(body, "plainLyrics"))?;
    (!s.trim().is_empty()).then_some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lrc_parses_stamps_offset_and_metadata() {
        let l = Lyrics::parse("\u{feff}[ti:Song]\n[ar:Band]\n[offset:+500]\n[00:12.00]First\n[00:05.5][01:00.25]Chorus\n\n[00:20]Last");
        assert!(l.synced);
        let got: Vec<_> = l.lines.iter().map(|x| (x.at_ms.unwrap(), x.text.as_str())).collect();
        assert_eq!(got, [(5000, "Chorus"), (11_500, "First"), (19_500, "Last"), (59_750, "Chorus")]);
        assert_eq!(l.current(0), None);
        assert_eq!(l.current(12_000), Some(1));
        assert_eq!(l.current(999_999), Some(3));
    }

    #[test]
    fn word_stamps_mark_how_far_the_line_is_sung() {
        let l = Lyrics::parse("[00:10.00]<00:10.00>Hello <00:11.00>bright <00:12.50>world<00:13.00>");
        assert_eq!(l.lines[0].text, "Hello bright world");
        assert_eq!(l.sung_len(0, 9_000), Some(0));
        assert_eq!(l.sung_len(0, 10_500), Some("Hello ".len()));
        assert_eq!(l.sung_len(0, 11_200), Some("Hello bright ".len()));
        assert_eq!(l.sung_len(0, 20_000), Some("Hello bright world".len()));
        assert_eq!(Lyrics::parse("[00:01.00]plain <b>").sung_len(0, 5000), None);
    }

    /// An ID3v2.4 tag holding one SYLT frame, as a song file starts.
    fn tag_with_sylt(enc: u8, entries: &[(&str, u32)]) -> Vec<u8> {
        let s = |t: &str| -> Vec<u8> {
            if enc == 1 {
                let mut v = vec![0xFF, 0xFE];
                v.extend(t.encode_utf16().flat_map(u16::to_le_bytes));
                v.extend([0, 0]);
                v
            } else {
                let mut v = t.as_bytes().to_vec();
                v.push(0);
                v
            }
        };
        let mut body = vec![enc, b'e', b'n', b'g', 2, 1];
        body.extend(s(""));
        for (t, ms) in entries {
            body.extend(s(t));
            body.extend(ms.to_be_bytes());
        }
        let ss = |n: usize| [(n >> 21) as u8 & 0x7f, (n >> 14) as u8 & 0x7f, (n >> 7) as u8 & 0x7f, n as u8 & 0x7f];
        let mut frame = b"SYLT".to_vec();
        frame.extend(ss(body.len()));
        frame.extend([0, 0]);
        frame.extend(body);
        let mut tag = b"ID3\x04\x00\x00".to_vec();
        tag.extend(ss(frame.len()));
        tag.extend(frame);
        tag.extend([0xFF, 0xFB, 0x90, 0x00]); // where the audio would start
        tag
    }

    #[test]
    fn sylt_lines_and_words_become_synced_lyrics() {
        let dir = std::env::temp_dir().join(format!("sylt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // one entry per line, UTF-8
        let p = dir.join("lines.mp3");
        std::fs::write(&p, tag_with_sylt(3, &[("First line", 1000), ("Second", 4500)])).unwrap();
        let l = Lyrics::load(&p).unwrap();
        let got: Vec<_> = l.lines.iter().map(|x| (x.at_ms.unwrap(), x.text.as_str())).collect();
        assert_eq!(got, [(1000, "First line"), (4500, "Second")]);
        // one entry per word, line breaks starting lines, UTF-16
        let p = dir.join("words.mp3");
        std::fs::write(&p, tag_with_sylt(1, &[("Hello ", 1000), ("world", 1500), ("\nNext ", 3000), ("one", 3400)])).unwrap();
        let l = Lyrics::load(&p).unwrap();
        assert_eq!(l.lines.iter().map(|x| x.text.as_str()).collect::<Vec<_>>(), ["Hello world", "Next one"]);
        assert_eq!(l.lines[1].at_ms, Some(3000));
        assert_eq!(l.sung_len(0, 1200), Some("Hello ".len()));
        assert_eq!(l.sung_len(1, 3500), Some("Next one".len()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ttml_lines_and_word_spans_become_synced_lyrics() {
        let xml = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div>
            <p begin="00:01.000" end="00:03.000">Plain line</p>
            <p begin="0:00:04.5"><span begin="4.5s">Hello</span> <span begin="00:05.250">world</span></p>
            <p>no time</p>
        </div></body></tt>"#;
        let l = Lyrics::parse(&ttml_to_lrc(xml).unwrap());
        let got: Vec<_> = l.lines.iter().map(|x| (x.at_ms.unwrap(), x.text.as_str())).collect();
        assert_eq!(got, [(1000, "Plain line"), (4500, "Hello world")]);
        assert_eq!(l.sung_len(1, 4600), Some("Hello ".len()));
        assert_eq!(l.sung_len(1, 6000), Some("Hello world".len()));
        assert_eq!(ttml_time("1500ms"), Some(1500));
        assert_eq!(ttml_time("01:02:03.5"), Some(3_723_500));
    }

    #[test]
    fn sync_editor_stamps_lines_in_order_and_takes_the_last_back() {
        let t = "[ti:Song]\nFirst\n\nSecond";
        let t = stamp_next_line(t, 1_250).unwrap();
        let t = stamp_next_line(&t, 65_000).unwrap();
        assert_eq!(t, "[ti:Song]\n[00:01.250]First\n\n[01:05.000]Second");
        assert_eq!(stamp_next_line(&t, 70_000), None);
        let t = unstamp_last_line(&t).unwrap();
        assert_eq!(t, "[ti:Song]\n[00:01.250]First\n\nSecond");
        assert_eq!(unstamp_last_line("[ti:Song]\nplain"), None);
    }

    #[test]
    fn plain_text_stays_unsynced() {
        let l = Lyrics::parse("\nLine one\n\nLine two\n\n");
        assert!(!l.synced);
        assert_eq!(l.lines.iter().map(|x| x.text.as_str()).collect::<Vec<_>>(), ["Line one", "", "Line two"]);
        assert_eq!(l.current(5000), None);
        assert_eq!(parse_stamp("1:02.345"), Some(62_345));
        assert_eq!(parse_stamp("ar:Band"), None);
    }

    #[test]
    fn lrclib_exact_then_search_synced_first() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let seen = std::thread::spawn(move || {
            let mut paths = Vec::new();
            for _ in 0..3 {
                let (mut c, _) = l.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = c.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap().to_string();
                let (code, body) = if path.contains("Known") && path.starts_with("/api/get") {
                    ("200 OK", r#"{"id":1,"plainLyrics":"plain","syncedLyrics":"[00:01.00]Hello\nWorld \u00e9"}"#)
                } else if path.starts_with("/api/get") {
                    ("404 Not Found", r#"{"code":404}"#)
                } else if path.contains("Plain") {
                    ("200 OK", r#"[{"id":2,"plainLyrics":"Just words","syncedLyrics":null}]"#)
                } else {
                    ("200 OK", "[]")
                };
                write!(c, "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                paths.push(path);
            }
            paths
        });
        assert_eq!(lrclib(&base, "A", "Known", "Alb", 61_500).unwrap().as_deref(), Some("[00:01.00]Hello\nWorld é"));
        assert_eq!(lrclib(&base, "A", "Plain", "", 1000).unwrap().as_deref(), Some("Just words"));
        let paths = seen.join().unwrap();
        assert!(paths[0].contains("duration=61") && paths[0].contains("album_name=Alb"), "{}", paths[0]);
        assert!(paths[1].starts_with("/api/get") && !paths[1].contains("album_name"));
        assert!(paths[2].starts_with("/api/search"));
    }
}
