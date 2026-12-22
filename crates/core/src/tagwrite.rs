//! Writing tags back into files: FLAC (Vorbis comments, PICTURE) and MP3 (ID3v2.3/2.4). The audio is copied
//! untouched; only the tag area is rebuilt. Other formats are refused rather than risked.

use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Title,
    Artist,
    Album,
    AlbumArtist,
    Genre,
    Year,
    Track,
    Composer,
}

impl Field {
    pub const ALL: [Field; 8] = [Field::Title, Field::Artist, Field::Album, Field::AlbumArtist, Field::Genre, Field::Year, Field::Track, Field::Composer];

    pub fn label(self) -> &'static str {
        match self {
            Field::Title => "Title",
            Field::Artist => "Artist",
            Field::Album => "Album",
            Field::AlbumArtist => "Album artist",
            Field::Genre => "Genre",
            Field::Year => "Year",
            Field::Track => "Track",
            Field::Composer => "Composer",
        }
    }

    fn vorbis(self) -> &'static str {
        match self {
            Field::Title => "TITLE",
            Field::Artist => "ARTIST",
            Field::Album => "ALBUM",
            Field::AlbumArtist => "ALBUMARTIST",
            Field::Genre => "GENRE",
            Field::Year => "DATE",
            Field::Track => "TRACKNUMBER",
            Field::Composer => "COMPOSER",
        }
    }

    /// ID3 frames this field replaces; the first is the one written.
    fn id3(self, v4: bool) -> &'static [&'static [u8; 4]] {
        match self {
            Field::Title => &[b"TIT2"],
            Field::Artist => &[b"TPE1"],
            Field::Album => &[b"TALB"],
            Field::AlbumArtist => &[b"TPE2"],
            Field::Genre => &[b"TCON"],
            Field::Year if v4 => &[b"TDRC", b"TYER"],
            Field::Year => &[b"TYER", b"TDRC"],
            Field::Track => &[b"TRCK"],
            Field::Composer => &[b"TCOM"],
        }
    }
}

/// What to change; anything left out stays as it is.
#[derive(Clone, Debug, Default)]
pub struct TagEdit {
    /// New text for these fields ("" removes the field).
    pub text: Vec<(Field, String)>,
    /// A front cover (JPEG or PNG) replacing any pictures.
    pub cover: Option<Vec<u8>>,
    /// Stars 1–5 (0 removes the rating).
    pub rating: Option<u8>,
}

/// Whether tags can be written to this file's format.
pub fn can_write(path: &Path) -> bool {
    matches!(path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref(), Some("flac" | "mp3"))
}

/// The file's new contents with `edit` applied.
pub fn rewrite(path: &Path, edit: &TagEdit) -> Result<Vec<u8>, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("flac") => rewrite_flac(&data, edit),
        Some("mp3") => rewrite_mp3(&data, edit),
        _ => Err("tags can only be written to FLAC and MP3 files so far".into()),
    }
}

fn mime(img: &[u8]) -> &'static str {
    if img.starts_with(b"\x89PNG") { "image/png" } else { "image/jpeg" }
}

// ---------------------------------------------------------------- FLAC

fn rewrite_flac(data: &[u8], edit: &TagEdit) -> Result<Vec<u8>, String> {
    if !data.starts_with(b"fLaC") {
        return Err("not a FLAC file".into());
    }
    let mut pos = 4;
    let mut blocks: Vec<(u8, &[u8])> = Vec::new();
    loop {
        let hdr = data.get(pos..pos + 4).ok_or("FLAC metadata is cut short")?;
        let (h, len) = (hdr[0], u32::from_be_bytes([0, hdr[1], hdr[2], hdr[3]]) as usize);
        let body = data.get(pos + 4..pos + 4 + len).ok_or("FLAC metadata is cut short")?;
        blocks.push((h & 0x7f, body));
        pos += 4 + len;
        if h & 0x80 != 0 {
            break;
        }
    }
    if blocks.first().map(|b| b.0) != Some(0) {
        return Err("FLAC file without STREAMINFO".into());
    }
    let (mut vendor, mut comments) = match blocks.iter().find(|b| b.0 == 4) {
        Some((_, body)) => parse_vorbis(body).ok_or("unreadable Vorbis comments")?,
        None => (b"Snowbeat".to_vec(), Vec::new()),
    };
    if vendor.is_empty() {
        vendor = b"Snowbeat".to_vec();
    }
    let mut set = |key: &str, v: &str| {
        comments.retain(|c| !c.split_once('=').is_some_and(|(k, _)| k.eq_ignore_ascii_case(key)));
        if !v.trim().is_empty() {
            comments.push(format!("{key}={}", v.trim()));
        }
    };
    for (f, v) in &edit.text {
        set(f.vorbis(), v);
    }
    if let Some(stars) = edit.rating {
        set("FMPS_RATING", "");
        set("RATING", &if stars == 0 { String::new() } else { (stars.min(5) as u32 * 20).to_string() });
    }
    let mut vc = Vec::new();
    vc.extend((vendor.len() as u32).to_le_bytes());
    vc.extend(&vendor);
    vc.extend((comments.len() as u32).to_le_bytes());
    for c in &comments {
        vc.extend((c.len() as u32).to_le_bytes());
        vc.extend(c.as_bytes());
    }
    let mut out_blocks: Vec<(u8, Vec<u8>)> = Vec::new();
    for (t, body) in &blocks {
        match t {
            1 | 4 => {}                            // padding and comments: rebuilt
            6 if edit.cover.is_some() => {}         // pictures: replaced
            _ => out_blocks.push((*t, body.to_vec())),
        }
    }
    out_blocks.insert(1, (4, vc));
    if let Some(img) = &edit.cover {
        let m = mime(img);
        let mut p = Vec::new();
        p.extend(3u32.to_be_bytes()); // front cover
        p.extend((m.len() as u32).to_be_bytes());
        p.extend(m.as_bytes());
        p.extend(0u32.to_be_bytes()); // no description
        p.extend([0u8; 16]); // width, height, depth, colors: unknown
        p.extend((img.len() as u32).to_be_bytes());
        p.extend(img);
        out_blocks.push((6, p));
    }
    out_blocks.push((1, vec![0; 1024])); // room for small edits later
    let mut out = b"fLaC".to_vec();
    let n = out_blocks.len();
    for (i, (t, body)) in out_blocks.iter().enumerate() {
        if body.len() >= 1 << 24 {
            return Err("a picture is too big for FLAC (16 MB)".into());
        }
        out.push(t | if i + 1 == n { 0x80 } else { 0 });
        out.extend(&(body.len() as u32).to_be_bytes()[1..]);
        out.extend(body);
    }
    out.extend(&data[pos..]);
    Ok(out)
}

fn parse_vorbis(b: &[u8]) -> Option<(Vec<u8>, Vec<String>)> {
    let u32le = |i: usize| b.get(i..i + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize);
    let vl = u32le(0)?;
    let vendor = b.get(4..4 + vl)?.to_vec();
    let mut i = 4 + vl;
    let n = u32le(i)?;
    i += 4;
    let mut out = Vec::with_capacity(n.min(1000));
    for _ in 0..n {
        let l = u32le(i)?;
        out.push(String::from_utf8_lossy(b.get(i + 4..i + 4 + l)?).into_owned());
        i += 4 + l;
    }
    Some((vendor, out))
}

// ---------------------------------------------------------------- MP3 / ID3v2

fn syncsafe(b: &[u8]) -> usize {
    b.iter().fold(0, |a, &x| (a << 7) | (x & 0x7f) as usize)
}

fn to_syncsafe(n: usize) -> [u8; 4] {
    [(n >> 21) as u8 & 0x7f, (n >> 14) as u8 & 0x7f, (n >> 7) as u8 & 0x7f, n as u8 & 0x7f]
}

fn rewrite_mp3(data: &[u8], edit: &TagEdit) -> Result<Vec<u8>, String> {
    let (v4, mut frames, audio_at): (bool, Vec<([u8; 4], [u8; 2], Vec<u8>)>, usize) = if data.starts_with(b"ID3") && data.len() >= 10 {
        let (ver, flags) = (data[3], data[5]);
        if ver != 3 && ver != 4 {
            return Err(format!("ID3v2.{ver} tags aren't supported for writing"));
        }
        if flags & 0xc0 != 0 {
            return Err("this file's ID3 tag uses unsynchronisation or an extended header; not rewritten".into());
        }
        let size = syncsafe(&data[6..10]);
        let end = 10 + size;
        let body = data.get(10..end).ok_or("ID3 tag is cut short")?;
        let mut frames = Vec::new();
        let mut i = 0;
        while i + 10 <= body.len() && body[i] != 0 {
            let id: [u8; 4] = body[i..i + 4].try_into().unwrap();
            let len = if ver == 4 { syncsafe(&body[i + 4..i + 8]) } else { u32::from_be_bytes(body[i + 4..i + 8].try_into().unwrap()) as usize };
            let fl = [body[i + 8], body[i + 9]];
            let b = body.get(i + 10..i + 10 + len).ok_or("ID3 frame is cut short")?;
            frames.push((id, fl, b.to_vec()));
            i += 10 + len;
        }
        // stopping before the padding means the sizes were read wrong (old iTunes wrote 2.4 tags with 2.3's sizes):
        // the frames after this would be lost
        if body[i.min(body.len())..].iter().any(|&b| b != 0) || frames.iter().any(|f: &([u8; 4], _, _)| !f.0.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())) {
            return Err("this file's ID3 tag isn't laid out as it should be; not rewritten".into());
        }
        (ver == 4, frames, end + if ver == 4 && flags & 0x10 != 0 { 10 } else { 0 })
    } else {
        (false, Vec::new(), 0)
    };
    // another format under an .mp3 name: a tag in front would make it unreadable
    let audio = data.get(audio_at..).unwrap_or_default();
    const OTHERS: [&[u8]; 8] = [b"RIFF", b"OggS", b"fLaC", b"MAC ", b"wvpk", b"TTA1", b"FORM", b"\x30\x26\xb2\x75"];
    if OTHERS.iter().any(|m| audio.starts_with(m)) || audio.get(4..8) == Some(b"ftyp") {
        return Err("this file isn't an MP3, whatever its name says; not rewritten".into());
    }
    let text = |v: &str| -> Vec<u8> {
        if v4 {
            let mut b = vec![3u8];
            b.extend(v.as_bytes());
            b
        } else {
            let mut b = vec![1u8, 0xff, 0xfe];
            b.extend(v.encode_utf16().flat_map(u16::to_le_bytes));
            b.extend([0, 0]);
            b
        }
    };
    for (f, v) in &edit.text {
        let ids = f.id3(v4);
        frames.retain(|fr| !ids.contains(&&fr.0));
        if !v.trim().is_empty() {
            frames.push((*ids[0], [0, 0], text(v.trim())));
        }
    }
    if let Some(stars) = edit.rating {
        frames.retain(|fr| &fr.0 != b"POPM");
        if stars > 0 {
            // Windows Media Player's email and byte steps, which most players read
            let mut b = b"Windows Media Player 9 Series\0".to_vec();
            b.push([1u8, 64, 128, 196, 255][stars.clamp(1, 5) as usize - 1]);
            frames.push((*b"POPM", [0, 0], b));
        }
    }
    if let Some(img) = &edit.cover {
        frames.retain(|fr| &fr.0 != b"APIC");
        let mut b = vec![0u8];
        b.extend(mime(img).as_bytes());
        b.extend([0, 3, 0]); // mime end, front cover, empty description
        b.extend(img);
        frames.push((*b"APIC", [0, 0], b));
    }
    let mut body = Vec::new();
    for (id, fl, b) in &frames {
        body.extend(id);
        body.extend(if v4 { to_syncsafe(b.len()) } else { (b.len() as u32).to_be_bytes() });
        body.extend(fl);
        body.extend(b);
    }
    body.extend([0u8; 1024]); // padding
    if body.len() >= 1 << 28 {
        return Err("tag too big".into());
    }
    let mut out = b"ID3".to_vec();
    out.extend([if v4 { 4 } else { 3 }, 0, 0]);
    out.extend(to_syncsafe(body.len()));
    out.extend(body);
    out.extend(data.get(audio_at..).ok_or("the ID3 tag is cut short")?);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_off_files_are_refused_not_a_crash() {
        let edit = TagEdit { text: vec![(Field::Title, "x".into())], ..Default::default() };
        // FLAC cut inside a metadata block header
        assert!(rewrite_flac(b"fLaC\x00\x00", &edit).is_err());
        // ID3v2.4 with the footer flag, ending right at the tag
        let mut mp3 = b"ID3\x04\x00\x10\x00\x00\x00\x00".to_vec();
        mp3.truncate(10);
        assert!(rewrite_mp3(&mp3, &edit).is_err());
    }

    #[test]
    fn odd_tags_and_other_formats_are_refused_whole() {
        let edit = TagEdit { text: vec![(Field::Title, "x".into())], ..Default::default() };
        let tag = |ver: u8, size: [u8; 4], len: usize| {
            let mut body = b"TIT2".to_vec();
            body.extend(size);
            body.extend([0, 0]);
            body.extend(vec![0u8; 1]);
            body.extend(vec![b'a'; len - 1]);
            body.extend(b"TPE1\0\0\0\x02\0\0\0b");
            body.extend([0u8; 32]);
            let mut f = b"ID3".to_vec();
            f.extend([ver, 0, 0]);
            f.extend(to_syncsafe(body.len()));
            f.extend(body);
            f.extend(b"\xff\xfb\x90\x00audio");
            f
        };
        // 128 bytes, written as 2.4 wants it, and as old iTunes did: that one would have lost the artist
        assert!(rewrite_mp3(&tag(4, [0, 0, 1, 0], 128), &edit).unwrap().windows(4).any(|w| w == b"TPE1"));
        assert!(rewrite_mp3(&tag(4, [0, 0, 0, 128], 128), &edit).is_err());
        assert!(rewrite_mp3(b"\0\0\0\x18ftypM4A ....", &edit).is_err());
        assert!(rewrite_mp3(b"OggS........", &edit).is_err());
    }
}
