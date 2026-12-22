//! Monkey's Audio (.ape, with ape-decoder) and WavPack (.wv, with wavicle): both pure Rust, both with APEv2 tags.

use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom, Read};
use std::path::Path;

use crate::codecs::{FormatDecoder, OpenedCustom, read_at};
use crate::decode::{TagRead, Tags};

/// APEv2 tags (both formats use them; keys like "Title", "Album Artist", "REPLAYGAIN_TRACK_GAIN").
fn ape_tags(path: &Path) -> Tags {
    let mut tags = Tags::default();
    if let Ok(mut f) = File::open(path)
        && let Ok(Some(t)) = ape_decoder::read_tag(&mut f)
    {
        for field in &t.fields {
            if let Some(v) = field.value_as_str() {
                tags.put(&field.name.to_ascii_lowercase(), v);
            }
        }
    }
    tags
}

/// Interleaved integer samples (`bits` wide; 8-bit is unsigned) as stereo f32.
fn to_stereo(pcm: &[i32], channels: usize, bits: u32, float: bool) -> Vec<f32> {
    let scale = 1.0 / (1u64 << (bits.clamp(8, 32) - 1)) as f32;
    let f = |s: i32| if float { f32::from_bits(s as u32) } else { s as f32 * scale };
    match channels {
        1 => pcm.iter().flat_map(|&s| [f(s); 2]).collect(),
        _ => pcm.chunks_exact(channels).flat_map(|c| [f(c[0]), f(c[1])]).collect(),
    }
}

/// What plays for a damaged block of `n` samples: the song goes on after it, in time.
fn silence(n: usize, skip: &mut usize) -> Vec<f32> {
    vec![0.0; n.min(1 << 20).saturating_sub(std::mem::take(skip)) * 2]
}

pub fn open_ape(path: &Path) -> Result<OpenedCustom, String> {
    let err = |e: ape_decoder::ApeError| format!("{}: {e}", path.display());
    let f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let dec = ape_decoder::ApeDecoder::new(BufReader::new(f)).map_err(err)?;
    let i = dec.info();
    if i.channels == 0 || i.channels > 2 || i.is_floating_point {
        return Err(format!("{}: {}-channel or float APE isn't supported", path.display(), i.channels));
    }
    let (rate, frames) = (i.sample_rate, i.total_samples);
    Ok(OpenedCustom {
        dec: Box::new(ApeDec { dec, frame: 0, skip: 0 }),
        rate,
        frames: Some(frames),
        tags: ape_tags(path),
    })
}

struct ApeDec {
    dec: ape_decoder::ApeDecoder<BufReader<File>>,
    frame: u32,
    /// Samples (per channel) to drop from the next frame, after a seek.
    skip: usize,
}

impl FormatDecoder for ApeDec {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        let i = self.dec.info();
        let (ch, bits, frames) = (i.channels as usize, i.bits_per_sample as u32, self.dec.total_frames());
        if self.frame >= frames {
            return None;
        }
        let n = if self.frame + 1 == frames { i.final_frame_blocks } else { i.blocks_per_frame };
        self.frame += 1;
        let bytes = match self.dec.decode_frame(self.frame - 1) {
            Ok(b) => b,
            // cut off or gone: the end
            Err(e @ ape_decoder::ApeError::Io(_)) => {
                crate::log(&e.to_string());
                return None;
            }
            Err(e) => {
                crate::log(&format!("a damaged APE frame plays as silence: {e}"));
                return Some(silence(n as usize, &mut self.skip));
            }
        };
        let width = (bits as usize).div_ceil(8);
        let pcm: Vec<i32> = bytes
            .chunks_exact(width)
            .map(|b| match width {
                1 => (b[0] as i32 - 128) << 24 >> 24,
                2 => i16::from_le_bytes([b[0], b[1]]) as i32,
                3 => i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8,
                _ => i32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            })
            .collect();
        let mut out = to_stereo(&pcm, ch, bits, false);
        let drop = (std::mem::take(&mut self.skip) * 2).min(out.len());
        out.drain(..drop);
        Some(out)
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let sample = ms * self.dec.info().sample_rate as u64 / 1000;
        let s = self.dec.seek(sample).map_err(|e| e.to_string())?;
        (self.frame, self.skip) = (s.frame_index, s.skip_samples as usize);
        Ok(())
    }
}

pub fn open_wv(path: &Path) -> Result<OpenedCustom, String> {
    let err = |e: String| format!("{}: {e}", path.display());
    let mut f = File::open(path).map_err(|e| err(e.to_string()))?;
    let size = f.metadata().map_err(|e| err(e.to_string()))?.len();
    // only the blocks' headers are read here: a whole album in one file is hundreds of megabytes.
    // each audio block: (byte offset, length, first sample, samples); blocks end where the tags begin
    let mut blocks = Vec::new();
    let mut off = 0u64;
    let mut head = [0u8; 32];
    while f.seek(SeekFrom::Start(off)).is_ok() && f.read_exact(&mut head).is_ok() {
        let Ok(h) = wavicle::BlockHeader::parse(&head) else { break };
        let len = h.block_len();
        if off + len as u64 > size {
            break;
        }
        if h.block_samples > 0 {
            blocks.push((off, len, h.block_index, h.block_samples as u64));
        }
        off += len as u64;
    }
    let first = blocks.first().ok_or_else(|| err("no WavPack audio".into()))?;
    let probe = read_at(&mut f, first.0, first.1).map_err(|e| err(e.to_string()))?;
    let probe = wavicle::decode_stream(&probe).map_err(|e| err(e.to_string()))?;
    if probe.channels > 2 {
        return Err(format!("{}: {}-channel WavPack isn't supported", path.display(), probe.channels));
    }
    let frames = blocks.iter().map(|b| b.2 + b.3).max();
    Ok(OpenedCustom {
        rate: probe.sample_rate,
        frames,
        tags: ape_tags(path),
        dec: Box::new(WvDec { f, blocks, next: 0, skip: 0, rate: probe.sample_rate }),
    })
}

struct WvDec {
    rate: u32,
    f: File,
    blocks: Vec<(u64, usize, u64, u64)>,
    next: usize,
    skip: usize,
}

impl FormatDecoder for WvDec {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        let &(off, len, _, n) = self.blocks.get(self.next)?;
        self.next += 1;
        let bytes = read_at(&mut self.f, off, len).ok()?;
        let d = match wavicle::decode_stream(&bytes) {
            Ok(d) => d,
            Err(e) => {
                crate::log(&format!("a damaged WavPack block plays as silence: {e}"));
                return Some(silence(n as usize, &mut self.skip));
            }
        };
        let mut out = to_stereo(&d.samples, d.channels as usize, d.bits_per_sample, d.is_float);
        let drop = (std::mem::take(&mut self.skip) * 2).min(out.len());
        out.drain(..drop);
        Some(out)
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let target = ms * self.rate as u64 / 1000;
        let i = self.blocks.iter().position(|b| target < b.2 + b.3).unwrap_or(self.blocks.len());
        self.next = i;
        self.skip = self.blocks.get(i).map_or(0, |b| target.saturating_sub(b.2) as usize);
        Ok(())
    }
}
