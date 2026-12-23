//! Raw AAC files (.aac, ADTS frames, MPEG-2 or MPEG-4) decoded with aac-decoder, which also does HE-AAC and
//! HE-AAC v2. Symphonia 0.5's own reader only knows MPEG-4 ADTS and has no SBR.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use aac_decoder::{Samples, Speaker, adts::Frame};

use crate::codecs::{FormatDecoder, OpenedCustom, parse_id3v2_text, synchsafe_u32};
use crate::decode::{Tags, downmix_to_stereo};
use crate::joined::ToRate;

/// ADTS sync with layer 0 (MP3 frames, which share the sync, never have layer 0).
pub fn is_adts(head: &[u8]) -> bool {
    head.len() >= 2 && head[0] == 0xFF && head[1] & 0xF6 == 0xF0
}

pub fn open(path: &Path) -> Result<OpenedCustom, String> {
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut f = File::open(path).map_err(err)?;
    let mut tags = Tags::default();
    let mut start = 0;
    let mut head = [0u8; 10];
    if f.read_exact(&mut head).is_ok() && head.starts_with(b"ID3") {
        start = 10 + synchsafe_u32(&head[6..10]) as u64;
        f.rewind().map_err(err)?;
        let mut tag = Vec::new();
        (&mut f).take(start).read_to_end(&mut tag).map_err(err)?;
        parse_id3v2_text(&mut tag, &mut tags);
    }
    f.seek(SeekFrom::Start(start)).map_err(err)?;
    let (offsets, mut parts) = frame_offsets(&mut f, start).map_err(err)?;
    let mut src = BufReader::new(f);
    // the first sound gives the real rate and frame size (HE-AAC: twice the header's rate, 2048 samples)
    let mut probe = None;
    let mut found: Option<(u32, usize)> = None;
    for &o in offsets.iter().take(32) {
        let bytes = read_frame(&mut src, o).map_err(err)?;
        let f = Frame::parse(&bytes).map_err(|e| format!("{e:?}"))?;
        if f.header().sample_rate() != parts[0].rate {
            break; // another stream, joined to the first
        }
        let d = probe.get_or_insert_with(|| aac_decoder::Decoder::from_adts(f.header()));
        if let Ok(s) = d.decode_adts(&f)
            && !s.is_empty()
        {
            if found.is_none_or(|(rate, _)| s.sample_rate() > rate) {
                found = Some((s.sample_rate(), wav_order(&s, &mut Vec::new())));
            }
            // a recording cut out of an HE-AAC stream can start without its treble, at half the rate: look on for it
            if s.sample_rate() > 24_000 {
                break;
            }
        }
    }
    let (rate, ch) = found.ok_or_else(|| format!("{}: no AAC audio", path.display()))?;
    let mut end = 0;
    for i in 0..parts.len() {
        parts[i].at = end;
        let frames = parts.get(i + 1).map_or(offsets.len(), |p| p.first) - parts[i].first;
        end = parts[i].time(parts[i].first + frames, rate);
    }
    let dec = AdtsDec { src, offsets, parts, next: 0, dec: None, warm: probe, skip: 0, rate, ch, conv: ToRate::default() };
    Ok(OpenedCustom { dec: Box::new(dec), rate, frames: Some(end), tags })
}

/// Frames in a row with one length and rate (a joined file has several such parts).
struct Part {
    /// Its first frame's number, and when it starts, in samples at the player's rate.
    first: usize,
    at: u64,
    /// Samples in each frame, at the rate its header gives (HE-AAC plays twice both).
    len: u64,
    rate: u32,
}

impl Part {
    /// When frame `i` starts, in samples at `rate`.
    fn time(&self, i: usize, rate: u32) -> u64 {
        self.at + (i - self.first) as u64 * self.len * rate as u64 / self.rate.max(1) as u64
    }
}

/// The longest an ADTS frame can be (its length has 13 bits).
const MAX_FRAME: usize = 8191;

/// Where each frame starts, from `start` on (where `f` is); junk between frames is skipped. The file goes through a
/// small window: a recording of hours is hundreds of megabytes.
fn frame_offsets(f: &mut impl Read, start: u64) -> std::io::Result<(Vec<u64>, Vec<Part>)> {
    // `buf` holds the file from `base` on, `at` is where we are in it
    let (mut buf, mut base, mut at, mut eof) = (Vec::new(), start, 0, false);
    let mut offsets = Vec::new();
    let mut parts: Vec<Part> = Vec::new();
    loop {
        if buf.len() - at <= MAX_FRAME && !eof {
            buf.drain(..at);
            base += at as u64;
            at = 0;
            eof = f.by_ref().take(256 * 1024).read_to_end(&mut buf)? == 0;
            continue;
        }
        if at >= buf.len() {
            return Ok((offsets, parts));
        }
        match Frame::parse(&buf[at..]) {
            Ok(f) => {
                let (len, rate) = (samples(f.header()), f.header().sample_rate());
                if parts.last().is_none_or(|p| (p.len, p.rate) != (len, rate)) {
                    parts.push(Part { first: offsets.len(), at: 0, len, rate });
                }
                offsets.push(base + at as u64);
                at += f.header().frame_length().max(1);
            }
            Err(_) => match aac_decoder::adts::resync(&buf[at..]) {
                Some(o) => at += o,
                None if eof => return Ok((offsets, parts)),
                // the last byte may be the first half of a sync
                None => at = buf.len() - 1,
            },
        }
    }
}

/// Samples in a frame, at its header's rate.
fn samples(h: &aac_decoder::adts::Header) -> u64 {
    1024 * h.raw_data_blocks() as u64
}

/// The frame at `off`, or what's left of the file there.
fn read_frame(src: &mut BufReader<File>, off: u64) -> std::io::Result<Vec<u8>> {
    let pos = src.stream_position()?;
    src.seek_relative(off as i64 - pos as i64)?;
    let mut head = [0u8; 7];
    src.read_exact(&mut head)?;
    let len = (usize::from(head[3] & 3) << 11 | usize::from(head[4]) << 3 | usize::from(head[5] >> 5)).max(7);
    let mut frame = head.to_vec();
    src.take(len as u64 - 7).read_to_end(&mut frame)?;
    Ok(frame)
}

/// A decoded AAC block in WAV channel order (AAC's own starts with the centre), into `out`; returns its channel count.
/// The count alone tells the player where each channel goes, so layouts it would mistake for another get silent channels
/// or a split back centre: 2.1, 3.1 and 4.1 become 5.1; 4.0 becomes 5.0; 6.0 becomes 6.1; 7.0 becomes 7.1.
pub fn wav_order(s: &Samples, out: &mut Vec<f32>) -> usize {
    use Speaker::*;
    let (x, ch) = (s.interleaved(), s.channels());
    out.clear();
    let Some(speakers) = s.speakers().filter(|sp| ch > 2 && sp.len() == ch) else {
        out.extend_from_slice(x);
        return ch;
    };
    let has = |w: Speaker| speakers.contains(&w);
    // the standard's "7.1" has two more speakers in front, but ffmpeg writes ordinary 7.1 under that number (and reads it
    // so): its "centre" pair is the front, its surrounds the backs, its outer front pair the sides
    let ordinary = ch == 8 && has(FrontLeftCenter) && has(SurroundLeft);
    let rank = |s: &Speaker| match s {
        FrontLeftCenter if ordinary => 0,
        FrontRightCenter if ordinary => 1,
        FrontLeft if ordinary => 11,
        FrontRight if ordinary => 12,
        FrontLeft => 0,
        FrontRight => 1,
        FrontCenter => 2,
        LowFrequency => 3,
        RearSurroundLeft => 4,
        RearSurroundRight => 5,
        FrontLeftCenter => 6,
        FrontRightCenter => 7,
        RearCenter => 8,
        SurroundLeft | SideSurroundLeft => 9,
        SurroundRight | SideSurroundRight => 10,
        _ => 13,
    };
    let mut order: Vec<usize> = (0..ch).collect();
    order.sort_by_key(|&i| rank(&speakers[i]));
    let (lfe, back) = (has(LowFrequency), has(RearCenter));
    if !(back && ch == 4 || lfe && ch < 6 || !lfe && (ch == 6 && back || ch == 7)) {
        for f in x.chunks_exact(ch) {
            out.extend(order.iter().map(|&i| f[i]));
        }
        return ch;
    }
    // where each output channel comes from (nowhere: silent), and how loud
    let at = |w: Speaker| speakers.iter().position(|s| *s == w);
    let mut from: Vec<(Option<usize>, f32)> = [FrontLeft, FrontRight, FrontCenter, LowFrequency].map(|w| (at(w), 1.0)).into();
    match ch {
        ..6 if back => {
            if !lfe {
                from.pop();
            }
            from.extend([(at(RearCenter), std::f32::consts::FRAC_1_SQRT_2); 2]);
        }
        ..6 => {
            let mut rest = order.iter().filter(|&&i| rank(&speakers[i]) > 3);
            from.extend([(rest.next().copied(), 1.0), (rest.next().copied(), 1.0)]);
        }
        _ => from.extend(order[3..].iter().map(|&i| (Some(i), 1.0))),
    }
    for f in x.chunks_exact(ch) {
        out.extend(from.iter().map(|&(i, g)| i.map_or(0.0, |i| f[i] * g)));
    }
    from.len()
}

/// Blocks decoded and thrown away before a seek's target, by the decoder that was already playing: an HE-AAC decoder
/// needs the last block for its treble, and one that starts anew has none at all until the file repeats its settings.
pub const PREROLL: usize = 4;

struct AdtsDec {
    src: BufReader<File>,
    offsets: Vec<u64>,
    /// Never empty.
    parts: Vec<Part>,
    next: usize,
    dec: Option<aac_decoder::Decoder>,
    /// The decoder `open` tried the file with: it knows the stream's settings, for a seek before anything has played.
    warm: Option<aac_decoder::Decoder>,
    skip: usize,
    rate: u32,
    /// Channels, as [`wav_order`] gives them.
    ch: usize,
    conv: ToRate,
}

impl AdtsDec {
    /// The next block, at the file's rate: mixed down to stereo, or with all channels in WAV order.
    fn next_block(&mut self, native: bool) -> Option<Vec<f32>> {
        let out_ch = if native { self.native_channels() as usize } else { 2 };
        loop {
            let &o = self.offsets.get(self.next)?;
            self.next += 1;
            let bytes = read_frame(&mut self.src, o).ok()?;
            let Ok(f) = Frame::parse(&bytes) else { continue };
            let dec = self.dec.get_or_insert_with(|| aac_decoder::Decoder::from_adts(f.header()));
            let mut x = Vec::new();
            let silence = |samples: u64, rate: u32| vec![0.0; (samples * self.rate as u64 / rate.max(1) as u64) as usize * out_ch];
            let (mut x, rate) = match dec.decode_adts(&f) {
                Ok(s) if s.is_empty() => continue,
                Ok(s) => match wav_order(&s, &mut x) {
                    ch if out_ch == 2 => (downmix_to_stereo(&x, ch), s.sample_rate()),
                    ch if ch == out_ch => (x, s.sample_rate()),
                    // the output was set up for the first block's channels: others would play as noise
                    _ => (silence(s.len() as u64, s.sample_rate()), self.rate),
                },
                // a corrupt frame is silent for its length: left out, all that follows would come too early
                Err(_) => (silence(samples(f.header()), f.header().sample_rate()), self.rate),
            };
            if rate != self.rate || self.conv.active() {
                x = self.conv.convert(&x, out_ch, rate, self.rate);
            }
            let drop = self.skip.min(x.len() / out_ch);
            self.skip -= drop;
            x.drain(..drop * out_ch);
            if !x.is_empty() {
                return Some(x);
            }
        }
    }
}

impl FormatDecoder for AdtsDec {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        self.next_block(false)
    }

    fn next_native(&mut self) -> Option<Vec<f32>> {
        self.next_block(true)
    }

    fn channels(&self) -> u16 {
        self.ch as u16
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let target = ms * self.rate as u64 / 1000;
        let part = |ok: &dyn Fn(&Part) -> bool| self.parts.iter().rfind(|p| ok(p)).unwrap_or(&self.parts[0]);
        let p = part(&|p| p.at <= target);
        let frame = p.first + ((target - p.at) * p.rate as u64 / (p.len * self.rate as u64)) as usize;
        self.next = frame.min(self.offsets.len()).saturating_sub(PREROLL);
        self.skip = (target - part(&|p| p.first <= self.next).time(self.next, self.rate)) as usize;
        self.conv = ToRate::default();
        self.dec = if self.next == 0 { None } else { self.dec.take().or(self.warm.take()) };
        Ok(())
    }
}
