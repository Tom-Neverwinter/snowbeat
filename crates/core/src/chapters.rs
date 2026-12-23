//! Chapters embedded in a file: ID3v2 `CHAP` frames (MP3 audiobooks and podcasts) and the Nero `chpl` atom in
//! M4B/M4A. shortcut: QuickTime chapter text tracks (`tref/chap`) aren't read; add them if a file shows none.

use std::io::Read;
use std::path::Path;

/// A chapter: where it starts (ms) and its title.
#[derive(Clone, Debug, PartialEq)]
pub struct Chapter {
    pub at_ms: u64,
    pub title: String,
}

/// The file's chapters in order; empty if it has none (or they can't be read).
pub fn read(path: &Path) -> Vec<Chapter> {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let Ok(mut f) = std::fs::File::open(path) else { return Vec::new() };
    let mut head = [0u8; 10];
    if f.read_exact(&mut head).is_err() {
        return Vec::new();
    }
    let mut out = if &head[..3] == b"ID3" {
        let size = syncsafe(&head[6..10]) as usize;
        let mut tag = vec![0u8; size.min(64 << 20)];
        if f.read_exact(&mut tag).is_err() {
            return Vec::new();
        }
        id3_chapters(head[3], &tag)
    } else if matches!(ext.as_str(), "m4a" | "m4b" | "mp4" | "aac") {
        read_moov(&mut f, head).map(|moov| mp4_chapters(&moov)).unwrap_or_default()
    } else {
        Vec::new()
    };
    out.sort_by_key(|c| c.at_ms);
    out
}

/// Steps over top-level atoms (without reading them) to the `moov` atom and returns it whole, header included.
fn read_moov(f: &mut std::fs::File, first: [u8; 10]) -> Option<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let mut pos = 0u64;
    let mut head = first[..8].to_vec();
    loop {
        if pos > 0 {
            f.seek(SeekFrom::Start(pos)).ok()?;
            head = vec![0u8; 8];
            f.read_exact(&mut head).ok()?;
        }
        let mut size = be32(&head[0..4]) as u64;
        if size == 1 {
            let mut big = [0u8; 8];
            f.seek(SeekFrom::Start(pos + 8)).ok()?;
            f.read_exact(&mut big).ok()?;
            size = u64::from_be_bytes(big);
        }
        if &head[4..8] == b"moov" {
            if size < 8 || size > 64 << 20 {
                return None;
            }
            let mut moov = vec![0u8; size as usize];
            f.seek(SeekFrom::Start(pos)).ok()?;
            f.read_exact(&mut moov).ok()?;
            return Some(moov);
        }
        if size < 8 {
            return None;
        }
        pos = pos.checked_add(size)?; // a made-up size went round to the same place for ever
    }
}

fn syncsafe(b: &[u8]) -> u32 {
    b.iter().fold(0, |a, &x| (a << 7) | (x & 0x7f) as u32)
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// Walks ID3v2.3/2.4 frames for CHAP; each CHAP holds sub-frames, of which TIT2 is the title.
fn id3_chapters(version: u8, tag: &[u8]) -> Vec<Chapter> {
    let mut out = Vec::new();
    for (id, body) in frames(version, tag) {
        if id != *b"CHAP" {
            continue;
        }
        let Some(nul) = body.iter().position(|&b| b == 0) else { continue };
        let rest = &body[nul + 1..];
        if rest.len() < 16 {
            continue;
        }
        let at_ms = be32(&rest[0..4]) as u64;
        let title = frames(version, &rest[16..]).find(|(id, _)| id == b"TIT2").map(|(_, b)| id3_text(b)).unwrap_or_default();
        out.push(Chapter { at_ms, title });
    }
    out
}

fn frames(version: u8, mut b: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        if b.len() < 10 || b[0] == 0 {
            return None;
        }
        let id = [b[0], b[1], b[2], b[3]];
        let size = if version >= 4 { syncsafe(&b[4..8]) } else { be32(&b[4..8]) } as usize;
        let body = b.get(10..10 + size)?;
        b = &b[10 + size..];
        Some((id, body))
    })
}

/// An ID3 text frame: an encoding byte, then Latin-1, UTF-16 (with BOM), UTF-16BE or UTF-8.
fn id3_text(b: &[u8]) -> String {
    let Some((&enc, t)) = b.split_first() else { return String::new() };
    let s = match enc {
        1 | 2 => {
            let (le, t) = match t {
                [0xff, 0xfe, r @ ..] => (true, r),
                [0xfe, 0xff, r @ ..] => (false, r),
                _ => (enc == 1, t),
            };
            let units: Vec<u16> =
                t.chunks_exact(2).map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
            String::from_utf16_lossy(&units)
        }
        3 => String::from_utf8_lossy(t).into_owned(),
        _ => t.iter().map(|&c| c as char).collect(),
    };
    s.trim_end_matches('\0').trim().to_string()
}

/// Finds moov/udta/chpl: version, flags, (v1: 4 reserved bytes), a count, then per chapter a start in 100 ns units
/// and a length-prefixed UTF-8 title.
fn mp4_chapters(file: &[u8]) -> Vec<Chapter> {
    let Some(chpl) = atom(file, b"moov").and_then(|m| atom(m, b"udta")).and_then(|u| atom(u, b"chpl")) else { return Vec::new() };
    let Some(&version) = chpl.first() else { return Vec::new() };
    let mut i = if version >= 1 { 8 } else { 4 };
    let Some(&n) = chpl.get(i) else { return Vec::new() };
    i += 1;
    let mut out = Vec::new();
    for _ in 0..n {
        let (Some(t), Some(&len)) = (chpl.get(i..i + 8), chpl.get(i + 8)) else { break };
        let start = u64::from_be_bytes(t.try_into().unwrap());
        let Some(title) = chpl.get(i + 9..i + 9 + len as usize) else { break };
        out.push(Chapter { at_ms: start / 10_000, title: String::from_utf8_lossy(title).trim().to_string() });
        i += 9 + len as usize;
    }
    out
}

/// The body of the first child atom called `name` (size 1 = 64-bit size; 0 = to the end).
fn atom<'a>(mut b: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    while b.len() >= 8 {
        let (mut size, mut head) = (be32(&b[0..4]) as u64, 8usize);
        if size == 1 {
            size = u64::from_be_bytes(b.get(8..16)?.try_into().ok()?);
            head = 16;
        } else if size == 0 {
            size = b.len() as u64;
        }
        let size = usize::try_from(size).ok()?.min(b.len());
        if size < head {
            return None;
        }
        if &b[4..8] == name {
            return Some(&b[head..size]);
        }
        b = &b[size..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [id.as_slice(), &(body.len() as u32).to_be_bytes(), &[0, 0], body].concat()
    }

    #[test]
    fn reads_mp3_chap_frames() {
        let chap = |eid: &str, at: u32, title: &str| {
            let tit2 = frame(b"TIT2", &[&[3u8], title.as_bytes()].concat());
            frame(b"CHAP", &[eid.as_bytes(), &[0], &at.to_be_bytes(), &(at + 1000).to_be_bytes(), &[0xff; 8], &tit2].concat())
        };
        let frames = [frame(b"TIT2", b"\x03Book"), chap("c2", 60_000, "Two"), chap("c1", 0, "One")].concat();
        let size = frames.len() as u32;
        let ss = [(size >> 21) as u8 & 0x7f, (size >> 14) as u8 & 0x7f, (size >> 7) as u8 & 0x7f, size as u8 & 0x7f];
        let file = [b"ID3\x03\x00\x00".as_slice(), &ss, &frames, &[0xff, 0xfb, 0x90, 0x00]].concat();
        let p = std::env::temp_dir().join(format!("chap-{}.mp3", std::process::id()));
        std::fs::write(&p, file).unwrap();
        let c = read(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(c, [Chapter { at_ms: 0, title: "One".into() }, Chapter { at_ms: 60_000, title: "Two".into() }]);
    }

    #[test]
    fn reads_m4b_chpl() {
        let atom = |name: &[u8; 4], body: &[u8]| [&((body.len() + 8) as u32).to_be_bytes(), name.as_slice(), body].concat();
        let entry = |at_ms: u64, t: &str| [(at_ms * 10_000).to_be_bytes().as_slice(), &[t.len() as u8], t.as_bytes()].concat();
        let chpl = atom(b"chpl", &[&[1u8, 0, 0, 0, 0, 0, 0, 0, 2], entry(0, "Intro").as_slice(), &entry(90_500, "Part 1")].concat());
        let file = [atom(b"ftyp", b"M4B "), atom(b"moov", &[atom(b"mvhd", &[0; 20]), atom(b"udta", &chpl)].concat())].concat();
        let p = std::env::temp_dir().join(format!("chap-{}.m4b", std::process::id()));
        std::fs::write(&p, file).unwrap();
        let c = read(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(c, [Chapter { at_ms: 0, title: "Intro".into() }, Chapter { at_ms: 90_500, title: "Part 1".into() }]);
    }
}
