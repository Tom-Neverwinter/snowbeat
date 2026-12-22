//! Playlist parsers and writers (`.m3u`, `.m3u8`, `.pls`, `.xspf`), following `docs/specs/formats/README.md` §5:
//! normalizes Windows/Unix separators, strips `file://` and percent-encoding, resolves relative paths against the
//! playlist's directory, and falls back to case-insensitive filename matching when moved from a PC to Android.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const PLAYLIST_EXTENSIONS: &[&str] = &["m3u", "m3u8", "pls", "xspf"];

/// The library's songs by lowercased file name; several can share one.
pub type ByName = HashMap<String, Vec<String>>;

/// Reads track references from an `.m3u`, `.m3u8`, `.pls`, or `.xspf` file and resolves each entry against
/// `playlist_path.parent()` or `known_by_filename` (lowercased filename -> full library path).
pub fn parse_playlist(playlist_path: &Path, known_by_filename: &ByName) -> Result<Vec<PathBuf>, String> {
    Ok(playlist_entries(playlist_path, known_by_filename)?.into_iter().filter_map(|(_, p)| p).collect())
}

/// Every entry of a playlist file as written (in an .m3u with the `#` lines above it, such as a stream's name), with the song it resolves to on this device (None: a stream URL,
/// or a song that isn't here, say not copied from the PC yet). A file that isn't there has none; one that can't be
/// read is an error, so nobody saves over it as if it were empty.
pub fn playlist_entries(playlist_path: &Path, known_by_filename: &ByName) -> Result<Vec<(String, Option<PathBuf>)>, String> {
    let bytes = match std::fs::read(playlist_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", playlist_path.display())),
    };
    let text = decode_text_lossy(&bytes);
    let ext = playlist_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let raw_entries = match ext.as_str() {
        "pls" => parse_pls(&text),
        "xspf" => parse_xspf(&text),
        _ => parse_m3u(&text),
    };

    let base_dir = playlist_path.parent().unwrap_or_else(|| Path::new("."));
    Ok(raw_entries
        .into_iter()
        .map(|raw| {
            let p = resolve_entry(raw.rsplit('\n').next().unwrap_or(&raw), base_dir, known_by_filename);
            (raw, p)
        })
        .collect())
}

/// A line of a written `.m3u8`: a song, with its `#EXTINF` title, artist and length, or an entry kept as written.
pub enum M3uLine {
    Song(PathBuf, String, String, u64),
    Raw(String),
}

/// Exports a list of track paths as an extended `.m3u8` UTF-8 playlist relative to `out_path.parent()` when possible.
pub fn write_m3u8(out_path: &Path, tracks: &[(PathBuf, String, String, u64)]) -> Result<(), String> {
    let lines: Vec<M3uLine> = tracks.iter().map(|(p, t, a, ms)| M3uLine::Song(p.clone(), t.clone(), a.clone(), *ms)).collect();
    write_m3u8_lines(out_path, &lines)
}

pub fn write_m3u8_lines(out_path: &Path, lines: &[M3uLine]) -> Result<(), String> {
    let base = out_path.parent().unwrap_or_else(|| Path::new("."));
    let mut s = String::from("#EXTM3U\n");
    for line in lines {
        let (path, title, artist, dur_ms) = match line {
            M3uLine::Song(p, t, a, ms) => (p, t, a, ms),
            M3uLine::Raw(raw) => {
                s.push_str(raw);
                s.push('\n');
                continue;
            }
        };
        let secs = (*dur_ms / 1000) as i64;
        let label = if artist.is_empty() {
            title.clone()
        } else {
            format!("{artist} - {title}")
        };
        s.push_str(&format!("#EXTINF:{secs},{label}\n"));
        let rel = path
            .strip_prefix(base)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| path.to_string_lossy().into_owned());
        s.push_str(&rel);
        s.push('\n');
    }
    // beside it, then renamed over it: a full disk or a crash leaves the old playlist whole. The name keeps the
    // extension, as Android only lets apps create files in Music/ that look like music
    let part = out_path.with_file_name(format!(".part-{}", out_path.file_name().unwrap_or_default().to_string_lossy()));
    let res = std::fs::write(&part, s.as_bytes()).and_then(|()| std::fs::rename(&part, out_path));
    if res.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    res.map_err(|e| e.to_string())
}

fn decode_text_lossy(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

fn parse_m3u(text: &str) -> Vec<String> {
    let (mut out, mut above) = (Vec::new(), String::new());
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("#EXTM3U")) {
        above.push_str(l);
        if l.starts_with('#') {
            above.push('\n');
        } else {
            out.push(std::mem::take(&mut above));
        }
    }
    out
}

fn parse_pls(text: &str) -> Vec<String> {
    let mut numbered: Vec<(usize, String)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some((k, v)) = line.split_once('=') {
            let k_low = k.trim().to_ascii_lowercase();
            if let Some(num_str) = k_low.strip_prefix("file")
                && let Ok(idx) = num_str.parse::<usize>()
            {
                let v = v.trim();
                if !v.is_empty() {
                    numbered.push((idx, v.to_string()));
                }
            }
        }
    }
    numbered.sort_by_key(|(i, _)| *i);
    numbered.into_iter().map(|(_, v)| v).collect()
}

fn parse_xspf(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<location>") {
        let after = &rest[start + 10..];
        let Some(end) = after.find("</location>") else { break };
        let loc = xml_unescape(after[..end].trim());
        if !loc.is_empty() {
            out.push(loc);
        }
        rest = &after[end + 11..];
    }
    out
}

fn xml_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = ((bytes[i + 1] as char).to_digit(16), (bytes[i + 2] as char).to_digit(16))
        {
            out.push(((h << 4) | l) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn resolve_entry(raw: &str, base_dir: &Path, known_by_filename: &ByName) -> Option<PathBuf> {
    let mut s = raw.trim().to_string();
    if s.starts_with("http://") || s.starts_with("https://") {
        return None;
    }
    if let Some(stripped) = s.strip_prefix("file:///") {
        s = if stripped.as_bytes().get(1) == Some(&b':') {
            stripped.to_string()
        } else {
            format!("/{stripped}")
        };
        s = percent_decode(&s);
    } else if let Some(stripped) = s.strip_prefix("file://") {
        s = percent_decode(stripped);
    }

    let direct = PathBuf::from(&s);
    if direct.is_file() {
        return Some(direct);
    }

    let norm = s.replace('\\', "/");
    let joined = base_dir.join(&norm);
    if joined.is_file() {
        return Some(joined);
    }

    // Fallback for PC playlists synced to Android: match by filename against the indexed SQLite library
    let fname = norm.rsplit('/').next()?.to_ascii_lowercase();
    // of several songs with that name ("01 Intro.mp3"), the one whose folders match the entry's furthest up
    let alike = |p: &str| {
        let p = p.replace('\\', "/");
        p.rsplit('/').zip(norm.rsplit('/')).take_while(|(a, b)| a.eq_ignore_ascii_case(b)).count()
    };
    known_by_filename.get(&fname)?.iter().rev().max_by_key(|p| alike(p)).map(PathBuf::from)
}
