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
            let (rate, per) = (s.sample_rate(), s.len() / s.channels().max(1));
            let ch = wav_order(&s, &mut Vec::new());
            let frames = Some(offsets.len() as u64 * per as u64);
            let dec = AdtsDec { src, offsets, next: 0, dec: None, per, skip: 0, rate, ch };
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
pub fn wav_order(s: &Samples, out: &mut Vec<f32>) -> usize {
    use Speaker::*;
    let (x, ch) = (s.interleaved(), s.channels());
    out.clear();
    let Some(speakers) = s.speakers().filter(|sp| ch > 2 && sp.len() == ch) else {
        out.extend_from_slice(x);
        return ch;
    };
    let rank = |s: &Speaker| match s {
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
        _ => 11,
    };
    let mut order: Vec<usize> = (0..ch).collect();
    order.sort_by_key(|&i| rank(&speakers[i]));
    // 4.0 is front three and one behind, where a WAV's four are two and two: the back one goes to both sides (5.0)
    let back = (ch == 4 && speakers[order[3]] == RearCenter).then(|| order[3]);
    for f in x.chunks_exact(ch) {
        match back {
            Some(b) => {
                let half = f[b] * std::f32::consts::FRAC_1_SQRT_2;
                out.extend([f[order[0]], f[order[1]], f[order[2]], half, half]);
            }
            None => out.extend(order.iter().map(|&i| f[i])),
        }
    }
    if back.is_some() { 5 } else { ch }
}

struct AdtsDec {
    src: BufReader<File>,
    offsets: Vec<u64>,
    next: usize,
    dec: Option<aac_decoder::Decoder>,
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
            // a corrupt frame: skip it
            let Ok(s) = dec.decode_adts(&f) else { continue };
            if s.is_empty() {
                continue;
            }
            let mut x = Vec::new();
            let ch = wav_order(&s, &mut x);
            x.drain(..(std::mem::take(&mut self.skip) * ch).min(x.len()));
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
        self.next = (target / self.per).min(self.offsets.len());
        self.skip = target - self.next * self.per;
        self.dec = None; // a fresh decoder for the new place
        Ok(())
    }
}
