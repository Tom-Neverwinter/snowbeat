//! WMA v1 and v2 (`.wma`): our own ASF reader and decoder. Only the format's fixed number tables
//! (wma_tables.rs) come from FFmpeg. WMA Pro, Lossless and Voice are different codecs and aren't played.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use symphonia::core::dsp::mdct::Imdct;

use crate::codecs::{FormatDecoder, OpenedCustom};
use crate::decode::Tags;
use crate::wma_tables as t;

// ---------------------------------------------------------------- ASF container

/// An ASF GUID as stored in the file: the first three fields are little-endian.
fn guid(s: &str) -> [u8; 16] {
    let hex: Vec<u8> = s.bytes().filter(|&c| c != b'-').collect();
    let b: Vec<u8> = hex.chunks(2).map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap()).collect();
    [b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]
}

const HEADER: &str = "75B22630-668E-11CF-A6D9-00AA0062CE6C";
const DATA: &str = "75B22636-668E-11CF-A6D9-00AA0062CE6C";
const FILE_PROPS: &str = "8CABDCA1-A947-11CF-8EE4-00C00C205365";
const STREAM_PROPS: &str = "B7DC0791-A9B7-11CF-8EE6-00C00C205365";
const AUDIO_MEDIA: &str = "F8699E40-5B4D-11CF-A8FD-00805F5C442B";
const AUDIO_SPREAD: &str = "BFC3CD50-618F-11CF-8BB2-00AA00B4E220";
const CONTENT_DESC: &str = "75B22633-668E-11CF-A6D9-00AA0062CE6C";
const EXT_CONTENT_DESC: &str = "D2D0A440-E307-11D2-97F0-00A0C95EA850";
const HEADER_EXT: &str = "5FBF03B5-A92E-11CF-8EE3-00C00C205365";
const METADATA: &str = "C5F8CBEA-5BAF-4877-8467-AA8C44FA4CCA";
const METADATA_LIB: &str = "44231C94-9498-49D1-A141-1D134E457054";

pub fn is_asf(head: &[u8]) -> bool {
    head.len() >= 16 && head[..16] == guid(HEADER)
}

/// Little-endian unsigned of `n` bytes at `i`; 0 past the end.
fn le(b: &[u8], i: usize, n: usize) -> u64 {
    b.get(i..i + n).map_or(0, |s| s.iter().rev().fold(0, |a, &x| a << 8 | x as u64))
}

/// UTF-16LE up to the first NUL.
fn utf16(b: &[u8]) -> String {
    let u: Vec<u16> = b.as_chunks::<2>().0.iter().map(|&p| u16::from_le_bytes(p)).take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&u).trim().to_string()
}

/// Each `(guid, body)` of a list of ASF objects.
fn objects(mut b: &[u8]) -> impl Iterator<Item = ([u8; 16], &[u8])> {
    std::iter::from_fn(move || {
        let size = le(b, 16, 8) as usize;
        if b.len() < 24 || size < 24 || size > b.len() {
            return None;
        }
        let g: [u8; 16] = b[..16].try_into().unwrap();
        let body = &b[24..size];
        b = &b[size..];
        Some((g, body))
    })
}

#[derive(Clone, Default)]
struct Fmt {
    tag: u16,
    channels: u16,
    rate: u32,
    avg_bytes: u32,
    block_align: u16,
    extra: Vec<u8>,
}

#[derive(Default)]
struct Header {
    packet_size: usize,
    packets: u64,
    duration_100ns: u64,
    preroll_ms: u64,
    data_start: u64,
    stream: u8,
    fmt: Option<Fmt>,
    /// Audio spread: (span, virtual packet length, virtual chunk length)
    spread: Option<(usize, usize, usize)>,
    tags: Tags,
    picture: Option<(u8, Vec<u8>)>,
}

impl Header {
    fn read(f: &mut File) -> Result<Header, String> {
        let mut top = [0u8; 30];
        f.read_exact(&mut top).map_err(|e| e.to_string())?;
        if !is_asf(&top) {
            return Err("not an ASF file".into());
        }
        let size = le(&top, 16, 8);
        if !(30..=64 << 20).contains(&size) {
            return Err("bad ASF header size".into());
        }
        let mut buf = vec![0u8; size as usize - 30];
        f.read_exact(&mut buf).map_err(|e| e.to_string())?;
        let mut h = Header::default();
        for (g, body) in objects(&buf) {
            h.object(&g, body);
        }
        let mut data = [0u8; 50];
        f.read_exact(&mut data).map_err(|e| e.to_string())?;
        if data[..16] != guid(DATA) {
            return Err("ASF data object missing".into());
        }
        h.data_start = size + 50;
        if h.packets == 0 {
            h.packets = le(&data, 40, 8);
        }
        if h.packet_size == 0 {
            return Err("ASF packets have no fixed size".into());
        }
        Ok(h)
    }

    fn object(&mut self, g: &[u8; 16], b: &[u8]) {
        if *g == guid(FILE_PROPS) {
            self.packets = le(b, 32, 8);
            self.duration_100ns = le(b, 40, 8);
            self.preroll_ms = le(b, 56, 8);
            let (min, max) = (le(b, 68, 4), le(b, 72, 4));
            // each packet is allocated at this size: over 1 MB is a broken header (0 is refused as "no fixed size")
            self.packet_size = if min == max && min <= 1 << 20 { min as usize } else { 0 };
        } else if *g == guid(STREAM_PROPS) && b.get(..16) == Some(&guid(AUDIO_MEDIA)) && self.fmt.is_none() {
            let ts_len = le(b, 40, 4) as usize;
            let ec_len = le(b, 44, 4) as usize;
            let Some(wf) = b.get(54..54 + ts_len) else { return };
            let ec = b.get(54 + ts_len..54 + ts_len + ec_len).unwrap_or(&[]);
            let tag = le(wf, 0, 2) as u16;
            if tag != 0x160 && tag != 0x161 && self.fmt.is_some() {
                return;
            }
            let cb = (le(wf, 16, 2) as usize).min(wf.len().saturating_sub(18));
            self.stream = (le(b, 48, 2) & 0x7F) as u8;
            self.fmt = Some(Fmt {
                tag,
                channels: le(wf, 2, 2) as u16,
                rate: le(wf, 4, 4) as u32,
                avg_bytes: le(wf, 8, 4) as u32,
                block_align: le(wf, 12, 2) as u16,
                extra: wf.get(18..18 + cb).unwrap_or(&[]).to_vec(),
            });
            if b.get(16..32) == Some(&guid(AUDIO_SPREAD)) && le(ec, 0, 1) > 1 {
                self.spread = Some((le(ec, 0, 1) as usize, le(ec, 1, 2) as usize, le(ec, 3, 2) as usize));
            }
        } else if *g == guid(CONTENT_DESC) {
            let lens: Vec<usize> = (0..5).map(|i| le(b, i * 2, 2) as usize).collect();
            let mut at = 10;
            let mut field = |n: usize| {
                let s = b.get(at..at + n).map(utf16).unwrap_or_default();
                at += n;
                s
            };
            self.tags.title = field(lens[0]);
            self.tags.artist = field(lens[1]);
        } else if *g == guid(EXT_CONTENT_DESC) {
            let mut at = 2;
            for _ in 0..le(b, 0, 2) {
                let nl = le(b, at, 2) as usize;
                let name = b.get(at + 2..at + 2 + nl).map(utf16).unwrap_or_default();
                at += 2 + nl;
                let ty = le(b, at, 2) as u16;
                let vl = le(b, at + 2, 2) as usize;
                let Some(v) = b.get(at + 4..at + 4 + vl) else { break };
                at += 4 + vl;
                self.tag(&name, ty, v);
            }
        } else if *g == guid(HEADER_EXT) {
            let n = le(b, 18, 4) as usize;
            for (g, body) in objects(b.get(22..22 + n).unwrap_or(&[])) {
                // one inside another is a broken file, and enough of them would overflow the stack
                if g != guid(HEADER_EXT) {
                    self.object(&g, body);
                }
            }
        } else if *g == guid(METADATA) || *g == guid(METADATA_LIB) {
            // records: language (lib only, else reserved), stream, name length, type, data length, name, data
            let mut at = 2;
            for _ in 0..le(b, 0, 2) {
                let nl = le(b, at + 4, 2) as usize;
                let ty = le(b, at + 6, 2) as u16;
                let vl = le(b, at + 8, 4) as usize;
                let name = b.get(at + 12..at + 12 + nl).map(utf16).unwrap_or_default();
                let Some(v) = b.get(at + 12 + nl..at + 12 + nl + vl) else { break };
                at += 12 + nl + vl;
                self.tag(&name, ty, v);
            }
        }
    }

    fn tag(&mut self, name: &str, ty: u16, v: &[u8]) {
        let text = match ty {
            0 => utf16(v),
            2 | 3 => le(v, 0, 4).to_string(),
            4 => le(v, 0, 8).to_string(),
            5 => le(v, 0, 2).to_string(),
            _ => String::new(),
        };
        let num = || text.split('/').next().and_then(|x| x.trim().parse::<u32>().ok()).unwrap_or(0);
        let db = || text.trim().trim_end_matches("dB").trim().parse::<f32>().ok();
        let tg = &mut self.tags;
        match name.to_ascii_lowercase().as_str() {
            "wm/albumtitle" => tg.album = text,
            "wm/albumartist" => tg.album_artist = text,
            "wm/genre" => tg.genre = text,
            "wm/composer" => tg.composer = text,
            "wm/lyrics" => tg.lyrics = text,
            // "2012" or "2012-04-17"
            "wm/year" => tg.year = text.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0),
            "wm/tracknumber" => tg.track = num(),
            "wm/track" if tg.track == 0 => tg.track = num() + 1, // the old 0-based field
            "wm/partofset" => tg.disc = num(),
            "replaygain_track_gain" => tg.rg_track = db(),
            "replaygain_album_gain" => tg.rg_album = db(),
            "replaygain_track_peak" => tg.rg_track_peak = db(),
            "replaygain_album_peak" => tg.rg_album_peak = db(),
            // picture type, size, MIME and description (UTF-16, NUL-ended), image; the front cover (3) wins
            "wm/picture" if ty == 1 && self.picture.as_ref().is_none_or(|p| p.0 != 3) => {
                let kind = le(v, 0, 1) as u8;
                let len = le(v, 1, 4) as usize;
                let mut at = 5;
                for _ in 0..2 {
                    while at + 1 < v.len() && (v[at] != 0 || v[at + 1] != 0) {
                        at += 2;
                    }
                    at += 2;
                }
                if let Some(img) = v.get(at..at + len) {
                    self.picture = Some((kind, img.to_vec()));
                }
            }
            _ => {}
        }
    }
}

/// The front cover (or first picture) in a `.wma` file's tags.
pub fn picture(path: &Path) -> Option<Vec<u8>> {
    Header::read(&mut File::open(path).ok()?).ok()?.picture.map(|p| p.1)
}

struct Cur<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.i..self.i.checked_add(n)?)?;
        self.i += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|s| s[0])
    }
    /// A field whose size is given by a 2-bit length type: none, byte, word, dword.
    fn var(&mut self, ty: u8) -> Option<u32> {
        let n = [0, 1, 2, 4][ty as usize & 3];
        self.take(n).map(|s| le(s, 0, n) as u32)
    }
}

/// Calls `f(stream, object number, offset in object, replicated data, data)` for each payload of a data packet.
fn payloads(p: &[u8], mut f: impl FnMut(u8, u32, u32, &[u8], &[u8])) -> Option<()> {
    let mut c = Cur { b: p, i: 0 };
    let mut flags = c.u8()?;
    if flags & 0x80 != 0 {
        c.take((flags & 0x0F) as usize)?; // error correction data
        flags = c.u8()?;
    }
    let prop = c.u8()?;
    let pkt_len = c.var(flags >> 5)? as usize;
    c.var(flags >> 1)?; // sequence
    let mut pad = c.var(flags >> 3)? as usize;
    c.take(6)?; // send time, duration
    if pkt_len > 0 && pkt_len < p.len() {
        pad += p.len() - pkt_len;
    }
    let end = p.len().checked_sub(pad)?;
    let multi = flags & 1 != 0;
    let (count, len_ty) = if multi { c.u8().map(|m| (m & 0x3F, m >> 6))? } else { (1, 0) };
    for _ in 0..count {
        let stream = c.u8()? & 0x7F;
        let obj = c.var(prop >> 4)?;
        let off = c.var(prop >> 2)?;
        let rlen = c.var(prop)? as usize;
        let repl = c.take(rlen)?;
        let len = if multi { c.var(len_ty)? as usize } else { end.checked_sub(c.i)? };
        let data = c.take(len)?;
        if rlen == 1 {
            // compressed payload: whole small objects, each after its length byte; `off` is the presentation time
            let mut d = Cur { b: data, i: 0 };
            let mut n = obj;
            while d.i < data.len() {
                let l = d.u8()? as usize;
                let sub = d.take(l)?;
                let mut r = [0u8; 8];
                r[..4].copy_from_slice(&(l as u32).to_le_bytes());
                r[4..].copy_from_slice(&off.to_le_bytes());
                f(stream, n, 0, &r, sub);
                n = n.wrapping_add(1);
            }
        } else {
            f(stream, obj, off, repl, data);
        }
    }
    Some(())
}

/// Audio spread undoes the interleaving of chunks across `span` virtual packets.
fn descramble(d: &[u8], span: usize, pkt: usize, chunk: usize) -> Vec<u8> {
    let mut out = d.to_vec();
    let mut o = 0;
    while o + chunk <= d.len() {
        let k = o / chunk;
        let src = (k / span + (k % span) * pkt / chunk) * chunk;
        if let Some(s) = d.get(src..src + chunk) {
            out[o..o + chunk].copy_from_slice(s);
        }
        o += chunk;
    }
    out
}

/// Reads the audio stream's media objects in order and cuts them into the decoder's superframes.
struct Demux {
    file: BufReader<File>,
    h: Header,
    next_packet: u64,
    obj: Vec<u8>,
    obj_num: u32,
    obj_size: usize,
    obj_ms: u64,
    in_obj: bool,
    /// (superframe, presentation time of its object in ms from the start)
    out: VecDeque<(Vec<u8>, u64)>,
}

impl Demux {
    /// False at the end of the data.
    fn read_packet(&mut self) -> bool {
        if self.next_packet >= self.h.packets {
            return false;
        }
        let mut p = vec![0u8; self.h.packet_size];
        let at = self.h.data_start + self.next_packet * self.h.packet_size as u64;
        if self.file.seek(SeekFrom::Start(at)).is_err() {
            return false;
        }
        // a cut-off file ends in a short packet: what's there still plays (the rest reads as zeros)
        let mut n = 0;
        while let Ok(k @ 1..) = self.file.read(&mut p[n..]) {
            n += k;
        }
        if n == 0 {
            return false;
        }
        self.next_packet += 1;
        let want = self.h.stream;
        let mut got = Vec::new();
        payloads(&p, |s, obj, off, repl, data| {
            if s == want {
                got.push((obj, off, le(repl, 0, 4) as usize, le(repl, 4, 4), data.to_vec()));
            }
        });
        for (obj, off, size, pres, data) in got {
            if off == 0 {
                self.obj.clear();
                self.obj_num = obj;
                self.obj_size = if size > 0 { size } else { data.len() };
                self.obj_ms = pres.saturating_sub(self.h.preroll_ms);
                self.in_obj = true;
            } else if !self.in_obj || obj != self.obj_num || off as usize != self.obj.len() {
                self.in_obj = false; // its start was lost: wait for the next object
                continue;
            }
            self.obj.extend_from_slice(&data);
            if self.obj.len() >= self.obj_size {
                self.in_obj = false;
                let mut o = std::mem::take(&mut self.obj);
                if let Some((span, pkt, chunk)) = self.h.spread
                    && chunk > 0
                    && o.len() == pkt * span
                {
                    o = descramble(&o, span, pkt, chunk);
                }
                let ba = self.h.fmt.as_ref().map_or(0, |f| f.block_align as usize);
                for sf in o.chunks_exact(ba.max(1)) {
                    self.out.push_back((sf.to_vec(), self.obj_ms));
                }
            }
        }
        true
    }
}

// ---------------------------------------------------------------- WMA v1/v2 decoder

/// MSB-first bit reader; reads past the end give zeros (checked with `over`).
struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
    end: usize,
}

impl<'a> Bits<'a> {
    fn new(b: &'a [u8], bits: usize) -> Self {
        Bits { b, pos: 0, end: bits.min(b.len() * 8) }
    }
    fn bit(&mut self) -> u32 {
        let v = if self.pos < self.end { (self.b[self.pos >> 3] >> (7 - (self.pos & 7))) & 1 } else { 0 };
        self.pos += 1;
        v as u32
    }
    fn get(&mut self, n: u32) -> u32 {
        (0..n).fold(0, |v, _| v << 1 | self.bit())
    }
    fn left(&self) -> isize {
        self.end as isize - self.pos as isize
    }
    fn over(&self) -> bool {
        self.pos > self.end
    }
}

/// A prefix code as a binary tree: a child > 0 is a node, < 0 is a leaf -(symbol + 1), 0 is no code.
struct Vlc(Vec<[i32; 2]>);

impl Vlc {
    fn new(codes: impl Iterator<Item = (u32, u8, u32)>) -> Self {
        let mut n = vec![[0i32; 2]];
        for (code, len, sym) in codes {
            let mut at = 0;
            for k in (0..len as u32).rev() {
                let b = (code >> k & 1) as usize;
                if k == 0 {
                    n[at][b] = -(sym as i32) - 1;
                } else {
                    if n[at][b] <= 0 {
                        n.push([0, 0]);
                        n[at][b] = (n.len() - 1) as i32;
                    }
                    at = n[at][b] as usize;
                }
            }
        }
        Vlc(n)
    }
    fn read(&self, b: &mut Bits) -> Option<u32> {
        let mut at = 0;
        loop {
            match self.0[at][b.bit() as usize] {
                c if c < 0 => return Some((-c - 1) as u32),
                0 => return None,
                c => at = c as usize,
            }
        }
    }
}

struct CoefTable {
    vlc: Vlc,
    run: Vec<u16>,
    level: Vec<f32>,
}

impl CoefTable {
    /// Symbol 0 is an escape, 1 ends the block, then (run, level) pairs: `levels[k]` runs for level k + 1.
    fn new(codes: &[u32], bits: &[u8], levels: &[u16]) -> Self {
        let n = codes.len();
        let vlc = Vlc::new((0..n).map(|i| (codes[i], bits[i], i as u32)));
        let (mut run, mut level) = (vec![0u16; n], vec![0f32; n]);
        let mut i = 2;
        for (k, &l) in levels.iter().enumerate() {
            for j in 0..l {
                if i < n {
                    run[i] = j;
                    level[i] = (k + 1) as f32;
                    i += 1;
                }
            }
        }
        CoefTable { vlc, run, level }
    }
}

const NOISE_TAB: usize = 8192;

struct Wma {
    version: u8,
    channels: usize,
    use_exp_vlc: bool,
    use_bit_reservoir: bool,
    use_variable_block_len: bool,
    use_noise_coding: bool,
    frame_len_bits: u32,
    frame_len: usize,
    nb_block_sizes: usize,
    byte_offset_bits: u32,
    block_align: usize,
    exponent_bands: Vec<Vec<u16>>,
    coefs_start: usize,
    coefs_end: Vec<usize>,
    high_band_start: Vec<usize>,
    exponent_high_bands: Vec<Vec<usize>>,
    windows: Vec<Vec<f32>>,
    imdct: Vec<Imdct>,
    noise_table: Vec<f32>,
    noise_index: usize,
    noise_mult: f32,
    coef: [CoefTable; 2],
    exp_vlc: Vlc,
    hgain_vlc: Vlc,
    lsp_cos: Vec<f32>,
    // state
    reset_block_lengths: bool,
    prev_block_len_bits: u32,
    block_len_bits: u32,
    next_block_len_bits: u32,
    block_len: usize,
    block_pos: usize,
    ms_stereo: bool,
    channel_coded: [bool; 2],
    exponents: [Vec<f32>; 2],
    exponents_bsize: [usize; 2],
    exponents_initialized: [bool; 2],
    max_exponent: [f32; 2],
    high_band_coded: [Vec<bool>; 2],
    high_band_values: [Vec<i32>; 2],
    coefs1: [Vec<f32>; 2],
    coefs: [Vec<f32>; 2],
    output: Vec<f32>,
    frame_out: [Vec<f32>; 2],
    last_superframe: Vec<u8>,
    last_bitoffset: usize,
}

impl Wma {
    fn new(f: &Fmt) -> Result<Wma, String> {
        let version = if f.tag == 0x160 { 1 } else { 2 };
        let channels = f.channels as usize;
        let rate = f.rate as usize;
        let bit_rate = f.avg_bytes as usize * 8;
        if !(1..=2).contains(&channels) || rate == 0 || rate > 50_000 || bit_rate == 0 || f.block_align == 0 {
            return Err(format!("WMA: unsupported stream ({channels} channels, {rate} Hz)"));
        }
        let e = &f.extra;
        let flags2 = match version {
            1 if e.len() >= 4 => le(e, 2, 2),
            2 if e.len() >= 6 => le(e, 4, 2),
            _ => 0,
        } as usize;
        let use_exp_vlc = flags2 & 1 != 0;
        let use_bit_reservoir = flags2 & 2 != 0;
        // a v2 flag value seen in broken files
        let use_variable_block_len = flags2 & 4 != 0 && !(version == 2 && e.len() >= 8 && flags2 == 0xd);

        let frame_len_bits: u32 = if rate <= 16_000 {
            9
        } else if rate <= 22_050 || (rate <= 32_000 && version == 1) {
            10
        } else {
            11
        };
        let frame_len = 1usize << frame_len_bits;
        let nb_block_sizes = if use_variable_block_len {
            let mut nb = ((flags2 >> 3) & 3) + 1;
            if bit_rate / channels >= 32_000 {
                nb += 2;
            }
            nb.min(frame_len_bits as usize - 7) + 1
        } else {
            1
        };

        // rate-dependent parameters, in f32 as the thresholds were tuned
        let mut use_noise_coding = true;
        let mut high_freq = rate as f32 * 0.5;
        let rate1 = if version == 2 {
            [44_100, 22_050, 16_000, 11_025, 8_000].into_iter().find(|&r| rate >= r).unwrap_or(rate)
        } else {
            rate
        };
        let bps = bit_rate as f32 / (channels * rate) as f32;
        let byte_offset_bits = ((bps * frame_len as f32 / 8.0 + 0.5) as u32).max(1).ilog2() + 2;
        if byte_offset_bits + 3 > 25 {
            return Err("WMA: bit rate too high".into());
        }
        let bps1 = if channels == 2 { bps * 1.6 } else { bps };
        match rate1 {
            44_100 if bps1 >= 0.61 => use_noise_coding = false,
            44_100 => high_freq *= 0.4,
            22_050 if bps1 >= 1.16 => use_noise_coding = false,
            22_050 if bps1 >= 0.72 => high_freq *= 0.7,
            22_050 => high_freq *= 0.6,
            16_000 if bps > 0.5 => high_freq *= 0.5,
            16_000 => high_freq *= 0.3,
            11_025 => high_freq *= 0.7,
            8_000 if bps <= 0.625 => high_freq *= 0.5,
            8_000 if bps > 0.75 => use_noise_coding = false,
            8_000 => high_freq *= 0.65,
            _ if bps >= 0.8 => high_freq *= 0.75,
            _ if bps >= 0.6 => high_freq *= 0.6,
            _ => high_freq *= 0.5,
        }

        // scale factor bands for each block size
        let coefs_start = if version == 1 { 3 } else { 0 };
        let mut exponent_bands = vec![Vec::new(); nb_block_sizes];
        let (mut coefs_end, mut high_band_start, mut exponent_high_bands) = (vec![], vec![], vec![]);
        for k in 0..nb_block_sizes {
            let block_len = frame_len >> k;
            let mut bands = Vec::new();
            if version == 1 {
                let mut lpos = 0;
                for &a in &t::CRITICAL_FREQS {
                    let pos = ((block_len * 2 * a as usize + (rate >> 1)) / rate).min(block_len);
                    bands.push((pos - lpos) as u16);
                    if pos >= block_len {
                        break;
                    }
                    lpos = pos;
                }
                // v1 keeps a single band list, the last block size's
                exponent_bands[0] = bands;
            } else {
                let a = frame_len_bits as usize - 7 - k;
                let table = match rate {
                    _ if a >= 3 => None,
                    r if r >= 44_100 => Some(t::EXPONENT_BAND_44100[a]),
                    r if r >= 32_000 => Some(t::EXPONENT_BAND_32000[a]),
                    r if r >= 22_050 => Some(t::EXPONENT_BAND_22050[a]),
                    _ => None,
                };
                if let Some(tb) = table {
                    bands = tb[1..=tb[0] as usize].iter().map(|&x| x as u16).collect();
                } else {
                    let mut lpos = 0;
                    for &a in &t::CRITICAL_FREQS {
                        let pos = (((block_len * 2 * a as usize + (rate << 1)) / (4 * rate)) << 2).min(block_len);
                        if pos > lpos {
                            bands.push((pos - lpos) as u16);
                        }
                        if pos >= block_len {
                            break;
                        }
                        lpos = pos;
                    }
                }
                exponent_bands[k] = bands;
            }
            let end = (frame_len - frame_len * 9 / 100) >> k;
            let hstart = ((block_len * 2) as f32 * high_freq / rate as f32 + 0.5) as usize;
            let mut high = Vec::new();
            let mut pos = 0;
            for &w in &exponent_bands[k] {
                let (s, e) = (pos.max(hstart), (pos + w as usize).min(end));
                pos += w as usize;
                if e > s {
                    high.push(e - s);
                }
            }
            coefs_end.push(end);
            high_band_start.push(hstart);
            exponent_high_bands.push(high);
        }

        let windows = (0..nb_block_sizes)
            .map(|k| {
                let n = frame_len >> k;
                (0..n).map(|i| ((i as f64 + 0.5) * std::f64::consts::PI / (2.0 * n as f64)).sin() as f32).collect()
            })
            .collect();
        let imdct = (0..nb_block_sizes).map(|k| Imdct::new_scaled(frame_len >> k, -1.0 / 32768.0)).collect();

        let noise_mult = if use_exp_vlc { 0.02f32 } else { 0.04 };
        let norm = (1.0 / (1u64 << 31) as f64 * 3f64.sqrt() * noise_mult as f64) as f32;
        let mut seed = 1u32;
        let noise_table = (0..NOISE_TAB)
            .map(|_| {
                seed = seed.wrapping_mul(314_159).wrapping_add(1);
                seed as i32 as f32 * norm
            })
            .collect();

        let mut tbl = 2;
        if rate >= 32_000 {
            if bps1 < 0.72 {
                tbl = 0;
            } else if bps1 < 1.16 {
                tbl = 1;
            }
        }
        let coef_sets: [(&[u32], &[u8], &[u16]); 6] = [
            (&t::COEF0_CODES, &t::COEF0_BITS, &t::LEVELS0),
            (&t::COEF1_CODES, &t::COEF1_BITS, &t::LEVELS1),
            (&t::COEF2_CODES, &t::COEF2_BITS, &t::LEVELS2),
            (&t::COEF3_CODES, &t::COEF3_BITS, &t::LEVELS3),
            (&t::COEF4_CODES, &t::COEF4_BITS, &t::LEVELS4),
            (&t::COEF5_CODES, &t::COEF5_BITS, &t::LEVELS5),
        ];
        let ct = |i: usize| CoefTable::new(coef_sets[i].0, coef_sets[i].1, coef_sets[i].2);
        let coef = [ct(tbl * 2), ct(tbl * 2 + 1)];

        let exp_vlc = Vlc::new((0..121).map(|i| (t::SCALE_CODES[i], t::SCALE_BITS[i], i as u32)));
        // canonical codes handed out in table order
        let mut acc = 0u64;
        let hgain_vlc = Vlc::new(t::HGAIN_HUFFTAB.iter().map(|&(sym, len)| {
            let code = (acc >> (32 - len)) as u32;
            acc += 1 << (32 - len);
            (code, len, sym as u32)
        }));
        let lsp_cos = (0..frame_len).map(|i| 2.0 * (std::f32::consts::PI / frame_len as f32 * i as f32).cos()).collect();

        let z = || vec![0f32; frame_len];
        Ok(Wma {
            version,
            channels,
            use_exp_vlc,
            use_bit_reservoir,
            use_variable_block_len,
            use_noise_coding,
            frame_len_bits,
            frame_len,
            nb_block_sizes,
            byte_offset_bits,
            block_align: f.block_align as usize,
            exponent_bands,
            coefs_start,
            coefs_end,
            high_band_start,
            exponent_high_bands,
            windows,
            imdct,
            noise_table,
            noise_index: 0,
            noise_mult,
            coef,
            exp_vlc,
            hgain_vlc,
            lsp_cos,
            reset_block_lengths: true,
            prev_block_len_bits: frame_len_bits,
            block_len_bits: frame_len_bits,
            next_block_len_bits: frame_len_bits,
            block_len: frame_len,
            block_pos: 0,
            ms_stereo: false,
            channel_coded: [false; 2],
            exponents: [z(), z()],
            exponents_bsize: [0; 2],
            exponents_initialized: [false; 2],
            max_exponent: [1.0; 2],
            high_band_coded: [vec![false; 25], vec![false; 25]],
            high_band_values: [vec![0; 25], vec![0; 25]],
            coefs1: [z(), z()],
            coefs: [z(), z()],
            output: vec![0f32; frame_len * 2],
            frame_out: [vec![0f32; frame_len * 2], vec![0f32; frame_len * 2]],
            last_superframe: Vec::new(),
            last_bitoffset: 0,
        })
    }

    /// After a seek: drop the carried-over frame and the overlap.
    fn flush(&mut self) {
        self.last_superframe.clear();
        self.last_bitoffset = 0;
        self.frame_out.iter_mut().for_each(|o| o.fill(0.0));
    }

    /// One superframe (`block_align` bytes) to interleaved stereo; Err drops the carried-over frame.
    fn decode_superframe(&mut self, buf: &[u8], out: &mut Vec<f32>) -> Result<(), ()> {
        let r = self.superframe(buf, out);
        if r.is_err() {
            self.last_superframe.clear();
        }
        r
    }

    fn superframe(&mut self, buf: &[u8], out: &mut Vec<f32>) -> Result<(), ()> {
        if buf.len() < self.block_align {
            return Err(());
        }
        let buf = &buf[..self.block_align];
        let mut gb = Bits::new(buf, buf.len() * 8);
        if !self.use_bit_reservoir {
            return self.frame(&mut gb, out);
        }
        gb.get(4); // superframe index
        let mut nb_frames = gb.get(4) as i32 - self.last_superframe.is_empty() as i32;
        if nb_frames <= 0 {
            // no frame ends here: the whole superframe continues the carried-over one
            if nb_frames < 0 || gb.left() <= 8 {
                return Err(());
            }
            for _ in 1..buf.len() {
                self.last_superframe.push(gb.get(8) as u8);
            }
            return Ok(());
        }
        let bit_offset = gb.get(self.byte_offset_bits + 3) as usize;
        if bit_offset as isize > gb.left() {
            return Err(());
        }
        if !self.last_superframe.is_empty() {
            // the frame begun in the previous superframe ends with the first bit_offset bits here
            let mut q = std::mem::take(&mut self.last_superframe);
            let carried = q.len() * 8 + bit_offset;
            let mut len = bit_offset;
            while len > 7 {
                q.push(gb.get(8) as u8);
                len -= 8;
            }
            if len > 0 {
                q.push((gb.get(len as u32) << (8 - len)) as u8);
            }
            let mut b = Bits::new(&q, carried);
            b.pos = self.last_bitoffset;
            self.frame(&mut b, out)?;
            nb_frames -= 1;
        }
        let pos = bit_offset + 4 + 4 + self.byte_offset_bits as usize + 3;
        if pos > buf.len() * 8 {
            return Err(());
        }
        let mut b = Bits::new(&buf[pos >> 3..], (buf.len() - (pos >> 3)) * 8);
        b.pos = pos & 7;
        self.reset_block_lengths = true;
        for _ in 0..nb_frames.max(0) {
            self.frame(&mut b, out)?;
        }
        // keep the start of the next frame
        let pos = b.pos + (pos & !7);
        self.last_bitoffset = pos & 7;
        self.last_superframe = buf.get(pos >> 3..).ok_or(())?.to_vec();
        Ok(())
    }

    fn frame(&mut self, b: &mut Bits, out: &mut Vec<f32>) -> Result<(), ()> {
        self.block_pos = 0;
        while !self.block(b)? {}
        if b.over() {
            return Err(());
        }
        let n = self.frame_len;
        let (l, r) = (&self.frame_out[0], &self.frame_out[self.channels - 1]);
        out.extend((0..n).flat_map(|i| [l[i], r[i]]));
        for o in &mut self.frame_out {
            o.copy_within(n.., 0);
            o[n..].fill(0.0);
        }
        Ok(())
    }

    /// One MDCT block; Ok(true) when the frame is complete.
    fn block(&mut self, b: &mut Bits) -> Result<bool, ()> {
        let fl = self.frame_len_bits;
        if self.use_variable_block_len {
            let n = (self.nb_block_sizes as u32 - 1).max(1).ilog2() + 1;
            let size = |b: &mut Bits| {
                let v = b.get(n) as usize;
                if v >= self.nb_block_sizes { Err(()) } else { Ok(fl - v as u32) }
            };
            if self.reset_block_lengths {
                self.reset_block_lengths = false;
                self.prev_block_len_bits = size(b)?;
                self.block_len_bits = size(b)?;
            } else {
                self.prev_block_len_bits = self.block_len_bits;
                self.block_len_bits = self.next_block_len_bits;
            }
            self.next_block_len_bits = size(b)?;
        } else {
            self.prev_block_len_bits = fl;
            self.block_len_bits = fl;
            self.next_block_len_bits = fl;
        }
        let bsize = (fl - self.block_len_bits) as usize;
        if bsize >= self.nb_block_sizes {
            return Err(());
        }
        self.block_len = 1 << self.block_len_bits;
        if self.block_pos + self.block_len > self.frame_len {
            return Err(());
        }
        let chs = self.channels;
        if chs == 2 {
            self.ms_stereo = b.bit() == 1;
        }
        for ch in 0..chs {
            self.channel_coded[ch] = b.bit() == 1;
        }
        if self.channel_coded[..chs].iter().any(|&c| c) {
            self.block_coefs(b, bsize)?;
        }

        let n4 = self.block_len / 2;
        for ch in 0..chs {
            if self.channel_coded[ch] {
                let (coefs, output) = (&self.coefs[ch][..self.block_len], &mut self.output[..self.block_len * 2]);
                self.imdct[bsize].imdct(coefs, output);
            } else if !(self.ms_stereo && ch == 1) {
                self.output.fill(0.0);
            }
            let index = self.frame_len / 2 + self.block_pos - n4;
            self.window(ch, index);
        }
        self.block_pos += self.block_len;
        Ok(self.block_pos >= self.frame_len)
    }

    fn block_coefs(&mut self, b: &mut Bits, bsize: usize) -> Result<(), ()> {
        let chs = self.channels;
        let mut total_gain = 1i32;
        loop {
            if b.left() < 7 {
                return Err(());
            }
            let a = b.get(7) as i32;
            total_gain += a;
            if a != 127 {
                break;
            }
        }
        let coef_nb_bits = match total_gain {
            ..=14 => 13,
            15..=31 => 12,
            32..=39 => 11,
            40..=44 => 10,
            _ => 9,
        };
        let mut nb_coefs = [self.coefs_end[bsize] - self.coefs_start; 2];
        let highs = &self.exponent_high_bands[bsize];
        if self.use_noise_coding {
            for ch in 0..chs {
                if self.channel_coded[ch] {
                    for (i, &w) in highs.iter().enumerate() {
                        let a = b.bit() == 1;
                        self.high_band_coded[ch][i] = a;
                        if a {
                            nb_coefs[ch] -= w;
                        }
                    }
                }
            }
            for ch in 0..chs {
                if self.channel_coded[ch] {
                    let mut val: Option<i32> = None;
                    for i in 0..highs.len() {
                        if self.high_band_coded[ch][i] {
                            let v = match val {
                                None => b.get(7) as i32 - 19,
                                Some(v) => v + self.hgain_vlc.read(b).ok_or(())? as i32 - 18,
                            };
                            val = Some(v);
                            self.high_band_values[ch][i] = v;
                        }
                    }
                }
            }
        }

        // short blocks may reuse the exponents
        if self.block_len_bits == self.frame_len_bits || b.bit() == 1 {
            for ch in 0..chs {
                if self.channel_coded[ch] {
                    if self.use_exp_vlc { self.exp_vlc_decode(b, ch)? } else { self.exp_lsp(b, ch) }
                    self.exponents_bsize[ch] = bsize;
                    self.exponents_initialized[ch] = true;
                }
            }
        }
        if (0..chs).any(|ch| self.channel_coded[ch] && !self.exponents_initialized[ch]) {
            return Err(());
        }

        // spectral coefficients: run/level codes
        let bl = self.block_len;
        for ch in 0..chs {
            if self.channel_coded[ch] {
                let tbl = &self.coef[(ch == 1 && self.ms_stereo) as usize];
                let ptr = &mut self.coefs1[ch][..bl];
                ptr.fill(0.0);
                let mut off = 0usize;
                while off < nb_coefs[ch] {
                    let code = tbl.vlc.read(b).ok_or(())? as usize;
                    if code > 1 {
                        off += tbl.run[code] as usize;
                        let v = tbl.level[code];
                        ptr[off & (bl - 1)] = if b.bit() == 1 { v } else { -v };
                    } else if code == 1 {
                        break;
                    } else {
                        let level = b.get(coef_nb_bits) as f32;
                        off += b.get(self.frame_len_bits) as usize;
                        ptr[off & (bl - 1)] = if b.bit() == 1 { level } else { -level };
                    }
                    off += 1;
                }
                if off > nb_coefs[ch] {
                    return Err(());
                }
            }
            if self.version == 1 && chs >= 2 {
                b.pos = (b.pos + 7) & !7;
            }
        }

        let mut mdct_norm = 1.0 / (bl / 2) as f32;
        if self.version == 1 {
            mdct_norm *= ((bl / 2) as f32).sqrt();
        }

        for ch in 0..chs {
            if !self.channel_coded[ch] {
                continue;
            }
            let esize = self.exponents_bsize[ch];
            let exps = &self.exponents[ch];
            // exponents were computed for block size `esize`; index them at this block's resolution
            let ex = |i: isize| exps[(((i << bsize) >> esize).max(0) as usize).min(exps.len() - 1)];
            let mult = 10f32.powf(total_gain as f32 * 0.05) / self.max_exponent[ch] * mdct_norm;
            let coefs1 = &self.coefs1[ch];
            let coefs = &mut self.coefs[ch];
            let mut c = 0usize;
            if self.use_noise_coding {
                let mut noise = || {
                    let v = self.noise_table[self.noise_index];
                    self.noise_index = (self.noise_index + 1) & (NOISE_TAB - 1);
                    v
                };
                for i in 0..self.coefs_start {
                    coefs[c] = noise() * ex(i as isize) * mult;
                    c += 1;
                }
                let highs = &self.exponent_high_bands[bsize];
                let hstart = self.high_band_start[bsize];
                // power of each noise-coded high band
                let mut exp_power = [0f32; 25];
                let mut last_high_band = 0;
                let mut e = ((hstart << bsize) >> esize) as isize;
                for (j, &n) in highs.iter().enumerate() {
                    if self.high_band_coded[ch][j] {
                        let e2: f32 = (0..n).map(|i| ex_at(exps, e, i, bsize, esize).powi(2)).sum();
                        exp_power[j] = e2 / n as f32;
                        last_high_band = j;
                    }
                    e += ((n << bsize) >> esize) as isize;
                }
                let mut e = ((self.coefs_start << bsize) >> esize) as isize;
                let mut k = 0usize;
                for j in -1..highs.len() as isize {
                    let n = if j < 0 { hstart - self.coefs_start } else { highs[j as usize] };
                    if j >= 0 && self.high_band_coded[ch][j as usize] {
                        let j = j as usize;
                        let ratio = if exp_power[last_high_band] > 0.0 { exp_power[j] / exp_power[last_high_band] } else { 0.0 };
                        let mult1 = ratio.sqrt() * 10f32.powf(self.high_band_values[ch][j] as f32 * 0.05)
                            / (self.max_exponent[ch] * self.noise_mult)
                            * mdct_norm;
                        for i in 0..n {
                            coefs[c] = noise() * ex_at(exps, e, i, bsize, esize) * mult1;
                            c += 1;
                        }
                    } else {
                        for i in 0..n {
                            coefs[c] = (coefs1[k] + noise()) * ex_at(exps, e, i, bsize, esize) * mult;
                            c += 1;
                            k += 1;
                        }
                    }
                    e += ((n << bsize) >> esize) as isize;
                }
                // above the coded range: noise at the last exponent
                let mult1 = mult * exps[(e + ((-(1isize << bsize)) >> esize)).clamp(0, exps.len() as isize - 1) as usize];
                while c < bl {
                    coefs[c] = noise() * mult1;
                    c += 1;
                }
            } else {
                coefs[..self.coefs_start].fill(0.0);
                c = self.coefs_start;
                for i in 0..nb_coefs[ch] {
                    coefs[c] = coefs1[i] * ex(i as isize) * mult;
                    c += 1;
                }
                coefs[c..bl].fill(0.0);
            }
        }

        if self.ms_stereo && self.channel_coded[1] {
            if !self.channel_coded[0] {
                self.coefs[0][..bl].fill(0.0);
                self.channel_coded[0] = true;
            }
            let [m, s] = &mut self.coefs;
            for (a, b) in m[..bl].iter_mut().zip(&mut s[..bl]) {
                (*a, *b) = (*a + *b, *a - *b);
            }
        }
        Ok(())
    }

    fn exp_vlc_decode(&mut self, b: &mut Bits, ch: usize) -> Result<(), ()> {
        let bands = &self.exponent_bands[(self.frame_len_bits - self.block_len_bits) as usize];
        let pow = |e: i32| 10f32.powf(e as f32 / 16.0);
        let q = &mut self.exponents[ch];
        let mut at = 0;
        let mut bi = 0;
        let mut max = 0f32;
        let mut last = 36;
        if self.version == 1 {
            last = b.get(5) as i32 + 10;
            let v = pow(last);
            max = v;
            let n = (*bands.first().ok_or(())? as usize).min(self.block_len);
            q[..n].fill(v);
            at = n;
            bi = 1;
        }
        while at < self.block_len {
            let code = self.exp_vlc.read(b).ok_or(())? as i32;
            last += code - 60;
            if !(-60..=95).contains(&last) {
                return Err(());
            }
            let v = pow(last);
            max = max.max(v);
            let n = *bands.get(bi).ok_or(())? as usize;
            bi += 1;
            let e = (at + n).min(self.block_len);
            q[at..e].fill(v);
            at = e;
        }
        self.max_exponent[ch] = max;
        Ok(())
    }

    /// WMA v1 at low rates: the spectral envelope as line spectral pairs.
    fn exp_lsp(&mut self, b: &mut Bits, ch: usize) {
        let lsp: Vec<f32> = (0..10).map(|i| t::LSP_CODEBOOK[i][b.get(if i == 0 || i >= 8 { 3 } else { 4 }) as usize]).collect();
        let mut max = 0f32;
        for i in 0..self.block_len {
            let w = self.lsp_cos[i];
            let (mut p, mut q) = (0.5f32, 0.5f32);
            for j in (1..10).step_by(2) {
                q *= w - lsp[j - 1];
                p *= w - lsp[j];
            }
            p *= p * (2.0 - w);
            q *= q * (2.0 + w);
            let v = (p + q).powf(-0.25);
            max = max.max(v);
            self.exponents[ch][i] = v;
        }
        self.max_exponent[ch] = max;
    }

    /// Windowed overlap-add of `output` into the frame at `index`; the slopes follow the neighbouring blocks' sizes.
    fn window(&mut self, ch: usize, index: usize) {
        let fl = self.frame_len_bits;
        let out = &mut self.frame_out[ch][index..];
        let inp = &self.output;
        let bl = self.block_len;
        if self.block_len_bits <= self.prev_block_len_bits {
            let w = &self.windows[(fl - self.block_len_bits) as usize];
            for i in 0..bl {
                out[i] += inp[i] * w[i];
            }
        } else {
            let pl = 1usize << self.prev_block_len_bits;
            let n = (bl - pl) / 2;
            let w = &self.windows[(fl - self.prev_block_len_bits) as usize];
            for i in 0..pl {
                out[n + i] += inp[n + i] * w[i];
            }
            out[n + pl..n + pl + n].copy_from_slice(&inp[n + pl..n + pl + n]);
        }
        let (out, inp) = (&mut out[bl..], &inp[bl..]);
        if self.block_len_bits <= self.next_block_len_bits {
            let w = &self.windows[(fl - self.block_len_bits) as usize];
            for i in 0..bl {
                out[i] = inp[i] * w[bl - 1 - i];
            }
        } else {
            let nl = 1usize << self.next_block_len_bits;
            let n = (bl - nl) / 2;
            let w = &self.windows[(fl - self.next_block_len_bits) as usize];
            out[..n].copy_from_slice(&inp[..n]);
            for i in 0..nl {
                out[n + i] = inp[n + i] * w[nl - 1 - i];
            }
            out[n + nl..n + nl + n].fill(0.0);
        }
    }
}

/// Exponent `i` of a band starting at offset `e` (in `esize` resolution), read at block size `bsize`.
fn ex_at(exps: &[f32], e: isize, i: usize, bsize: usize, esize: usize) -> f32 {
    let at = e + (((i as isize) << bsize) >> esize);
    exps[at.clamp(0, exps.len() as isize - 1) as usize]
}

// ---------------------------------------------------------------- player glue

pub fn open(path: &Path) -> Result<OpenedCustom, String> {
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut h = Header::read(&mut f)?;
    let fmt = h.fmt.clone().ok_or("WMA: no audio stream")?;
    match fmt.tag {
        0x160 | 0x161 => {}
        0x162 => return Err("WMA Pro isn't supported".into()),
        0x163 => return Err("WMA Lossless isn't supported".into()),
        0x0A => return Err("WMA Voice isn't supported".into()),
        t => return Err(format!("ASF audio codec 0x{t:x} isn't supported")),
    }
    let wma = Wma::new(&fmt)?;
    let rate = fmt.rate;
    let ms = (h.duration_100ns / 10_000).saturating_sub(h.preroll_ms);
    let frames = (ms > 0).then(|| ms * rate as u64 / 1000);
    let tags = std::mem::take(&mut h.tags);
    h.picture = None;
    let demux = Demux {
        file: BufReader::new(f),
        h,
        next_packet: 0,
        obj: Vec::new(),
        obj_num: 0,
        obj_size: 0,
        obj_ms: 0,
        in_obj: false,
        out: VecDeque::new(),
    };
    // the decoder's output lags its input by two frames
    let skip = wma.frame_len as u64 * 2;
    Ok(OpenedCustom { dec: Box::new(WmaDecoder { demux, wma, rate, skip, ended: false }), rate, frames, tags })
}

struct WmaDecoder {
    demux: Demux,
    wma: Wma,
    rate: u32,
    /// Stereo frames still to drop: the decoder's delay at the start, up to the target after a seek.
    skip: u64,
    ended: bool,
}

impl FormatDecoder for WmaDecoder {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        loop {
            let Some((sf, _)) = self.demux.out.pop_front() else {
                if self.demux.read_packet() {
                    continue;
                }
                if std::mem::replace(&mut self.ended, true) {
                    return None;
                }
                // the last frame's second half is still in the overlap buffer
                let w = &self.wma;
                let (l, r) = (&w.frame_out[0], &w.frame_out[w.channels - 1]);
                return Some((0..w.frame_len).flat_map(|i| [l[i], r[i]]).collect());
            };
            let mut out = Vec::new();
            if self.wma.decode_superframe(&sf, &mut out).is_err() {
                crate::log("WMA: bad superframe skipped");
            }
            let drop = (self.skip as usize * 2).min(out.len());
            self.skip -= drop as u64 / 2;
            out.drain(..drop);
            if !out.is_empty() {
                return Some(out);
            }
        }
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let d = &mut self.demux;
        let total = (d.h.duration_100ns / 10_000).saturating_sub(d.h.preroll_ms).max(1);
        // audio packets are close to constant rate: start a little early and drop up to the target
        let p = (ms.saturating_sub(500) as u128 * d.h.packets as u128 / total as u128) as u64;
        d.next_packet = p.min(d.h.packets);
        d.out.clear();
        d.in_obj = false;
        self.wma.flush();
        self.ended = false;
        // find the first whole object after that point
        while d.out.is_empty() {
            if !d.read_packet() {
                self.skip = 0;
                self.ended = true;
                return Ok(());
            }
        }
        let at = d.out.front().map_or(ms, |s| s.1);
        // an object's time already includes the decoder's two-frame delay (measured against ffmpeg)
        self.skip = ms.saturating_sub(at) * self.rate as u64 / 1000;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_bytes_match_the_file_layout() {
        assert_eq!(guid(HEADER)[..4], [0x30, 0x26, 0xB2, 0x75]);
        assert_eq!(guid(HEADER)[15], 0x6C);
    }

    #[test]
    fn vlc_reads_canonical_codes() {
        // 0 -> a, 10 -> b, 11 -> c
        let v = Vlc::new([(0b0, 1, 0), (0b10, 2, 1), (0b11, 2, 2)].into_iter());
        let data = [0b0101_1000u8];
        let mut b = Bits::new(&data, 8);
        assert_eq!([v.read(&mut b), v.read(&mut b), v.read(&mut b)], [Some(0), Some(1), Some(2)]);
    }

    #[test]
    fn single_payload_packet() {
        // no ECC, single payload, padding as a byte, 1-byte object/offset/replicated lengths
        let mut p = vec![0x08, 0b0101_0101, 2, 0, 0, 0, 0, 0, 0];
        p.extend([0x81, 7, 0, 8]); // stream 1 (key), object 7, offset 0, 8 replicated bytes
        p.extend(4u32.to_le_bytes());
        p.extend(1000u32.to_le_bytes());
        p.extend([1, 2, 3, 4, 0, 0]); // data, then 2 bytes of padding
        let mut got = vec![];
        payloads(&p, |s, o, off, r, d| got.push((s, o, off, le(r, 4, 4), d.to_vec()))).unwrap();
        assert_eq!(got, [(1, 7, 0, 1000, vec![1, 2, 3, 4])]);
    }

    /// `WMA_IN=a.wma WMA_OUT=a.f32 cargo test -p player-core --lib wma_dump -- --ignored`: raw f32 stereo, for
    /// comparing with `ffmpeg -i a.wma -f f32le -ac 2 ref.f32`
    #[test]
    #[ignore]
    fn wma_dump() {
        let (i, o) = (std::env::var("WMA_IN").unwrap(), std::env::var("WMA_OUT").unwrap());
        let mut d = open(Path::new(&i)).unwrap();
        if let Ok(ms) = std::env::var("WMA_SEEK") {
            d.dec.seek_ms(ms.parse().unwrap()).unwrap();
        }
        let mut raw = Vec::new();
        while let Some(b) = d.dec.next_stereo() {
            raw.extend(b.iter().flat_map(|x| x.to_le_bytes()));
        }
        std::fs::write(o, raw).unwrap();
        eprintln!("{} Hz, {:?} frames, {:?}", d.rate, d.frames, d.tags);
    }
}
