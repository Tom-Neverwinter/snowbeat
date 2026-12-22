//! Raw AAC files (.aac, ADTS frames, MPEG-2 or MPEG-4) decoded with aac-decoder, which also does HE-AAC and
//! HE-AAC v2. Symphonia 0.5's own reader only knows MPEG-4 ADTS and has no SBR.

use std::path::Path;

use aac_decoder::{Samples, Speaker, adts::Frame};

use crate::codecs::{FormatDecoder, OpenedCustom, parse_id3v2_text, synchsafe_u32};
use crate::decode::{Tags, downmix_to_stereo};

/// ADTS sync with layer 0 (MP3 frames, which share the sync, never have layer 0).
pub fn is_adts(head: &[u8]) -> bool {
    head.len() >= 2 && head[0] == 0xFF && head[1] & 0xF6 == 0xF0
}

pub fn open(path: &Path) -> Result<OpenedCustom, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut tags = Tags::default();
    let mut start = 0;
    if bytes.starts_with(b"ID3") && bytes.len() >= 10 {
        start = (10 + synchsafe_u32(&bytes[6..10]) as usize).min(bytes.len());
        parse_id3v2_text(&mut bytes[..start].to_vec(), &mut tags);
    }
    // where each frame starts; junk between frames is skipped
    let mut offsets = Vec::new();
    let mut off = start;
    while off < bytes.len() {
        match Frame::parse(&bytes[off..]) {
            Ok(f) => {
                offsets.push(off);
                off += f.header().frame_length().max(1);
            }
            Err(_) => match aac_decoder::adts::resync(&bytes[off + 1..]) {
                Some(o) => off += o + 1,
                None => break,
            },
        }
    }
    // the first sound gives the real rate and frame size (HE-AAC: twice the header's rate, 2048 samples)
    let mut probe = None;
    for &o in offsets.iter().take(32) {
        let f = Frame::parse(&bytes[o..]).map_err(|e| format!("{e:?}"))?;
        let d = probe.get_or_insert_with(|| aac_decoder::Decoder::from_adts(f.header()));
        if let Ok(s) = d.decode_adts(&f)
            && !s.is_empty()
        {
            let (rate, per) = (s.sample_rate(), s.len() / s.channels().max(1));
            let frames = Some(offsets.len() as u64 * per as u64);
            let dec = AdtsDec { bytes, offsets, next: 0, dec: None, per, skip: 0, rate };
            return Ok(OpenedCustom { dec: Box::new(dec), rate, frames, tags });
        }
    }
    Err(format!("{}: no AAC audio", path.display()))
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
    bytes: Vec<u8>,
    offsets: Vec<usize>,
    next: usize,
    dec: Option<aac_decoder::Decoder>,
    /// Output samples per channel in each frame.
    per: usize,
    skip: usize,
    rate: u32,
}

impl FormatDecoder for AdtsDec {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        loop {
            let &o = self.offsets.get(self.next)?;
            self.next += 1;
            let Ok(f) = Frame::parse(&self.bytes[o..]) else { continue };
            let dec = self.dec.get_or_insert_with(|| aac_decoder::Decoder::from_adts(f.header()));
            // a corrupt frame: skip it
            let Ok(s) = dec.decode_adts(&f) else { continue };
            if s.is_empty() {
                continue;
            }
            let mut x = Vec::new();
            let ch = wav_order(&s, &mut x);
            let mut out = downmix_to_stereo(&x, ch);
            let drop = (std::mem::take(&mut self.skip) * 2).min(out.len());
            out.drain(..drop);
            if !out.is_empty() {
                return Some(out);
            }
        }
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let target = (ms * self.rate as u64 / 1000) as usize;
        self.next = (target / self.per).min(self.offsets.len());
        self.skip = target - self.next * self.per;
        self.dec = None; // a fresh decoder for the new place
        Ok(())
    }
}
