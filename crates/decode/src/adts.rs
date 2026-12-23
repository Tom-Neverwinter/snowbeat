//! Raw AAC files (.aac, ADTS frames, MPEG-2 or MPEG-4) decoded with aac-decoder, which also does HE-AAC and
//! HE-AAC v2. Symphonia 0.5's own reader only knows MPEG-4 ADTS and has no SBR.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use aac_decoder::{Samples, Speaker, adts::Frame};

use crate::codecs::{FormatDecoder, OpenedCustom, parse_id3v2_text, synchsafe_u32};
use crate::decode::{Tags, downmix_to_stereo};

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
    let offsets = frame_offsets(&mut f, start).map_err(err)?;
    let mut src = BufReader::new(f);
    // the first sound gives the real rate and frame size (HE-AAC: twice the header's rate, 2048 samples)
    let mut probe = None;
    for &o in offsets.iter().take(32) {
        let bytes = read_frame(&mut src, o).map_err(err)?;
        let f = Frame::parse(&bytes).map_err(|e| format!("{e:?}"))?;
        let d = probe.get_or_insert_with(|| aac_decoder::Decoder::from_adts(f.header()));
        if let Ok(s) = d.decode_adts(&f)
            && !s.is_empty()
        {
            let (rate, per) = (s.sample_rate(), s.len()); // `len` is per channel
            let ch = wav_order(&s, &mut Vec::new());
            let frames = Some(offsets.len() as u64 * per as u64);
            let dec = AdtsDec { src, offsets, next: 0, dec: None, warm: probe, per, skip: 0, rate, ch };
            return Ok(OpenedCustom { dec: Box::new(dec), rate, frames, tags });
        }
    }
    Err(format!("{}: no AAC audio", path.display()))
}

/// The longest an ADTS frame can be (its length has 13 bits).
const MAX_FRAME: usize = 8191;

/// Where each frame starts, from `start` on (where `f` is); junk between frames is skipped. The file goes through a
/// small window: a recording of hours is hundreds of megabytes.
fn frame_offsets(f: &mut impl Read, start: u64) -> std::io::Result<Vec<u64>> {
    // `buf` holds the file from `base` on, `at` is where we are in it
    let (mut buf, mut base, mut at, mut eof) = (Vec::new(), start, 0, false);
    let mut offsets = Vec::new();
    loop {
        if buf.len() - at <= MAX_FRAME && !eof {
            buf.drain(..at);
            base += at as u64;
            at = 0;
            eof = f.by_ref().take(256 * 1024).read_to_end(&mut buf)? == 0;
            continue;
        }
        if at >= buf.len() {
            return Ok(offsets);
        }
        match Frame::parse(&buf[at..]) {
            Ok(f) => {
                offsets.push(base + at as u64);
                at += f.header().frame_length().max(1);
            }
            Err(_) => match aac_decoder::adts::resync(&buf[at..]) {
                Some(o) => at += o,
                None if eof => return Ok(offsets),
                // the last byte may be the first half of a sync
                None => at = buf.len() - 1,
            },
        }
    }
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
    next: usize,
    dec: Option<aac_decoder::Decoder>,
    /// The decoder `open` tried the file with: it knows the stream's settings, for a seek before anything has played.
    warm: Option<aac_decoder::Decoder>,
    /// Output samples per channel in each frame.
    per: usize,
    skip: usize,
    rate: u32,
    /// Channels, as [`wav_order`] gives them.
    ch: usize,
}

impl AdtsDec {
    /// The next block with all its channels, in WAV order, and how many those are.
    fn next_block(&mut self) -> Option<(Vec<f32>, usize)> {
        loop {
            let &o = self.offsets.get(self.next)?;
            self.next += 1;
            let bytes = read_frame(&mut self.src, o).ok()?;
            let Ok(f) = Frame::parse(&bytes) else { continue };
            let dec = self.dec.get_or_insert_with(|| aac_decoder::Decoder::from_adts(f.header()));
            let mut x = Vec::new();
            let ch = match dec.decode_adts(&f) {
                Ok(s) if s.is_empty() => continue,
                Ok(s) => wav_order(&s, &mut x),
                // a corrupt frame is silent for its length: left out, all that follows would come too early
                Err(_) => {
                    x.resize(self.per * self.ch, 0.0);
                    self.ch
                }
            };
            let drop = self.skip.min(x.len() / ch);
            self.skip -= drop;
            x.drain(..drop * ch);
            if !x.is_empty() {
                return Some((x, ch));
            }
        }
    }
}

impl FormatDecoder for AdtsDec {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        self.next_block().map(|(x, ch)| downmix_to_stereo(&x, ch))
    }

    fn next_native(&mut self) -> Option<Vec<f32>> {
        loop {
            let (x, ch) = self.next_block()?;
            // the output was set up for the first block's channels: a stray block with others would play as noise
            match self.native_channels() as usize {
                2 => return Some(downmix_to_stereo(&x, ch)),
                n if n == ch => return Some(x),
                _ => continue,
            }
        }
    }

    fn channels(&self) -> u16 {
        self.ch as u16
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let target = (ms * self.rate as u64 / 1000) as usize;
        self.next = (target / self.per).min(self.offsets.len()).saturating_sub(PREROLL);
        self.skip = target - self.next * self.per;
        self.dec = if self.next == 0 { None } else { self.dec.take().or(self.warm.take()) };
        Ok(())
    }
}
