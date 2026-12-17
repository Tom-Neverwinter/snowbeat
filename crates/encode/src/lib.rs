//! Multi-format audio encoders, a crate of their own so other projects can reuse them:
//! - **MP3 (`.mp3`)**: LAME CBR/VBR (`192` / `256` / `320` kbps) with ID3v2.3 metadata and LAME gapless frame.
//! - **M4A Apple Lossless (`.m4a`)**: pure-Rust compressing ALAC encoder (adaptive Rice + 4th-order LMS predictor)
//!   inside an ISO-BMFF MP4 container with `udta/meta/ilst` iTunes metadata atoms.
//! - **FLAC (`.flac`)**: pure-Rust lossless FLAC (`flacenc`) with injected `VORBIS_COMMENT` metadata block & MD5.
//! - **Opus (`.opus`, `.ogg`, `.caf`)**: pure-Rust RFC 6716 / RFC 7845 Opus (`opus-pure`) in Ogg and Apple CAF
//!   containers with automatic 48 kHz resampling and sample-accurate gapless pre-skip/end-trim.
//! - **WAV (`.wav`)**: 16-bit PCM, 24-bit PCM, and 32-bit IEEE Float RIFF WAVE with `LIST/INFO` tags.
//! - **AIFF (`.aiff`)**: 16-bit big-endian `FORM/AIFF` with 80-bit IEEE extended `COMM` rate and text chunks.
//! - **True Audio (`.tta`)**: pure-Rust lossless `TTA1` encoder with ID3v2.3 tags, seek table, and IEEE CRC-32.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use flacenc::component::BitRepr;
use flacenc::error::Verify;
#[cfg(feature = "mp3")]
use mp3lame_encoder::{Bitrate, Builder as LameBuilder, DualPcm, FlushGap, Quality};
use opus_pure::{
    Application, CafOpusWriter, MAX_PACKET_BYTES, OggOpusWriter, OpusEncoder, OpusHead, OpusTags, Signal,
};
use std::borrow::Cow;

pub mod tta;
mod tags;
pub use tags::Tags;
use tta::{TtaFilter, TtaRice};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeFormat {
    Mp3 { kbps: u32 },
    M4aAlac,
    Flac,
    Opus { kbps: u32 },
    OggOpus { kbps: u32 },
    CafOpus { kbps: u32 },
    Wav16,
    Wav24,
    Wav32Float,
    Aiff16,
    Tta,
}

pub const ALL_PRESETS: &[EncodeFormat] = &[
    EncodeFormat::Mp3 { kbps: 320 },
    EncodeFormat::Mp3 { kbps: 192 },
    EncodeFormat::M4aAlac,
    EncodeFormat::Flac,
    EncodeFormat::Opus { kbps: 192 },
    EncodeFormat::OggOpus { kbps: 192 },
    EncodeFormat::Wav16,
    EncodeFormat::Wav24,
    EncodeFormat::Wav32Float,
    EncodeFormat::Aiff16,
    EncodeFormat::CafOpus { kbps: 192 },
    EncodeFormat::Tta,
];

impl EncodeFormat {
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Mp3 { .. } => "mp3",
            Self::M4aAlac => "m4a",
            Self::Flac => "flac",
            Self::Opus { .. } => "opus",
            Self::OggOpus { .. } => "ogg",
            Self::CafOpus { .. } => "caf",
            Self::Wav16 | Self::Wav24 | Self::Wav32Float => "wav",
            Self::Aiff16 => "aiff",
            Self::Tta => "tta",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Mp3 { kbps: 320 } => "MP3 320 kbps",
            Self::Mp3 { .. } => "MP3 192 kbps",
            Self::M4aAlac => "M4A (ALAC Lossless)",
            Self::Flac => "FLAC (Lossless)",
            Self::Opus { .. } => "Opus (.opus 192k)",
            Self::OggOpus { .. } => "Ogg (.ogg Opus 192k)",
            Self::CafOpus { .. } => "CAF (Apple Opus)",
            Self::Wav16 => "WAV (16-bit PCM)",
            Self::Wav24 => "WAV (24-bit PCM)",
            Self::Wav32Float => "WAV (32-bit Float)",
            Self::Aiff16 => "AIFF (16-bit PCM)",
            Self::Tta => "TTA (True Audio Lossless)",
        }
    }

    pub const fn short_id(self) -> &'static str {
        match self {
            Self::Mp3 { kbps: 320 } => "mp3_320",
            Self::Mp3 { .. } => "mp3_192",
            Self::M4aAlac => "m4a_alac",
            Self::Flac => "flac",
            Self::Opus { .. } => "opus_192",
            Self::OggOpus { .. } => "ogg_192",
            Self::CafOpus { .. } => "caf_192",
            Self::Wav16 => "wav_16",
            Self::Wav24 => "wav_24",
            Self::Wav32Float => "wav_32f",
            Self::Aiff16 => "aiff_16",
            Self::Tta => "tta",
        }
    }

    pub fn from_short_id(s: &str) -> Self {
        ALL_PRESETS
            .iter()
            .copied()
            .find(|p| p.short_id() == s)
            .unwrap_or(Self::Mp3 { kbps: 320 })
    }
}

/// An output path inside `out_dir`: `src`'s filename stem with the format's extension, or `stem (2)`, `(3)`…
/// when that is taken (another album's `01 Intro`, or on storage that ignores case, the source itself).
pub fn output_path_for(src: &Path, out_dir: &Path, fmt: EncodeFormat) -> PathBuf {
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "track".into());
    let ext = fmt.extension();
    let candidate = out_dir.join(format!("{stem}.{ext}"));
    if candidate != src && !candidate.exists() {
        return candidate;
    }
    (2..).map(|n| out_dir.join(format!("{stem} ({n}).{ext}"))).find(|p| !p.exists()).unwrap()
}

/// Encodes interleaved stereo `f32` PCM (`[-1.0, 1.0]`) at `rate` Hz into `dst` atomically via a `.part` temp file.
pub fn encode_pcm(
    samples_stereo: &[f32],
    rate: u32,
    tags: &Tags,
    dst: &Path,
    fmt: EncodeFormat,
) -> Result<(), String> {
    encode_pcm_with_progress(samples_stereo, rate, tags, dst, fmt, None)
}

pub fn encode_pcm_with_progress(
    samples_stereo: &[f32],
    rate: u32,
    tags: &Tags,
    dst: &Path,
    fmt: EncodeFormat,
    progress: Option<&dyn Fn(f32)>,
) -> Result<(), String> {
    encode_any(samples_stereo, 2, rate, tags, dst, fmt, progress)
}

/// [`encode_pcm`] for mono or stereo: `samples` interleaved with `channels` (1 or 2) channels. MP3 (`mp3-pure`),
/// Opus (Ogg) and FLAC keep mono as one channel; the other formats get it doubled to stereo. Opus at 8, 12, 16 or
/// 24 kHz is coded at that rate; at 24 kbps per channel or less it is coded as speech (VOIP mode).
pub fn encode_pcm_channels(
    samples: &[f32],
    channels: u16,
    rate: u32,
    tags: &Tags,
    dst: &Path,
    fmt: EncodeFormat,
) -> Result<(), String> {
    encode_any(samples, channels, rate, tags, dst, fmt, None)
}

fn encode_any(
    samples: &[f32],
    ch: u16,
    rate: u32,
    tags: &Tags,
    dst: &Path,
    fmt: EncodeFormat,
    progress: Option<&dyn Fn(f32)>,
) -> Result<(), String> {
    if !matches!(ch, 1 | 2) {
        return Err(format!("encode_pcm takes 1 or 2 channels, not {ch}"));
    }
    if samples.len() < ch as usize || !samples.len().is_multiple_of(ch as usize) {
        return Err(format!("encode_pcm requires non-empty interleaved samples ({ch} channels)"));
    }
    if rate == 0 {
        return Err("encode_pcm requires a non-zero sample rate".into());
    }
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }

    if let Some(cb) = progress {
        cb(0.48);
    }

    // the stereo-only encoders get mono doubled
    let stereo = || -> Cow<'_, [f32]> {
        if ch == 2 { Cow::Borrowed(samples) } else { Cow::Owned(samples.iter().flat_map(|&s| [s, s]).collect()) }
    };
    let tmp = dst.with_extension(format!("{}.part", fmt.extension()));
    let res = match fmt {
        #[cfg(feature = "mp3")]
        EncodeFormat::Mp3 { kbps } => encode_mp3(&stereo(), rate, tags, &tmp, kbps, progress),
        #[cfg(all(feature = "mp3-pure", not(feature = "mp3")))]
        EncodeFormat::Mp3 { kbps } => encode_mp3_pure(samples, ch, rate, tags, &tmp, kbps, progress),
        #[cfg(not(any(feature = "mp3", feature = "mp3-pure")))]
        EncodeFormat::Mp3 { .. } => {
            Err("MP3 encoding needs player-encode's `mp3` (LAME) or `mp3-pure` feature".to_string())
        }
        EncodeFormat::M4aAlac => encode_m4a_alac(&stereo(), rate, tags, &tmp, progress),
        EncodeFormat::Flac => encode_flac(samples, ch, rate, tags, &tmp, progress),
        EncodeFormat::Opus { kbps } | EncodeFormat::OggOpus { kbps } => {
            encode_ogg_opus(samples, ch, rate, tags, &tmp, kbps, progress)
        }
        EncodeFormat::CafOpus { kbps } => encode_caf_opus(&stereo(), rate, &tmp, kbps, progress),
        EncodeFormat::Wav16 => encode_wav(&stereo(), rate, tags, &tmp, WavDepth::Int16),
        EncodeFormat::Wav24 => encode_wav(&stereo(), rate, tags, &tmp, WavDepth::Int24),
        EncodeFormat::Wav32Float => encode_wav(&stereo(), rate, tags, &tmp, WavDepth::Float32),
        EncodeFormat::Aiff16 => encode_aiff16(&stereo(), rate, tags, &tmp),
        EncodeFormat::Tta => encode_tta(&stereo(), rate, tags, &tmp, progress),
    };

    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // rename replaces dst itself; deleting it first would lose it if the rename then failed
    std::fs::rename(&tmp, dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    if let Some(cb) = progress {
        cb(1.0);
    }
    Ok(())
}

// =============================================================================
// Shared DSP Helpers: Sample Quantization, Catmull-Rom Resampler & ID3v2.3 Writer
// =============================================================================

thread_local! {
    static DITHER_RNG: std::cell::Cell<u32> = const { std::cell::Cell::new(0x9E37_79B9) };
}

/// TPDF dither: the sum of two uniform ±0.5 LSB values, so the rounding error becomes plain noise instead of
/// distortion that follows the music (heard on fades and quiet passages).
#[inline]
fn tpdf_lsb() -> f32 {
    DITHER_RNG.with(|c| {
        let mut x = c.get();
        let mut next = || {
            // xorshift32
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as f32 / u32::MAX as f32 - 0.5
        };
        let v = next() + next();
        c.set(x);
        v
    })
}

/// Float to 16-bit with TPDF dither. A sample already on the 16-bit grid (from a 16-bit source, `i16 / 32768`)
/// needs no requantizing and comes back exactly, so 16-bit audio stays bit-exact in FLAC, WAV, ALAC, TTA and AIFF;
/// digital silence stays silent. Any other sample is scaled and dithered as before.
#[inline]
fn f32_to_i16(s: f32) -> i16 {
    let s = s.clamp(-1.0, 1.0);
    let grid = s * 32_768.0;
    if grid.fract() == 0.0 {
        return grid.min(32_767.0) as i16;
    }
    (s * 32_767.0 + tpdf_lsb()).round().clamp(-32_768.0, 32_767.0) as i16
}

#[cfg(test)]
#[test]
fn sixteen_bit_samples_come_back_exactly() {
    for i in i16::MIN..=i16::MAX {
        assert_eq!(f32_to_i16(i as f32 / 32_768.0), i);
    }
}

#[cfg(test)]
#[test]
fn dither_turns_a_sub_lsb_tone_into_noise_not_silence() {
    // a sine smaller than one 16-bit step: without dither it rounds to all zeros and is lost
    let tiny: Vec<i16> = (0..48_000).map(|i| f32_to_i16((i as f32 * 0.01).sin() * 0.4 / 32_767.0)).collect();
    assert!(tiny.iter().any(|&v| v != 0));
    assert!(tiny.iter().all(|&v| v.abs() <= 2), "only ±1–2 LSB of noise");
    let mean = tiny.iter().map(|&v| v as f64).sum::<f64>() / tiny.len() as f64;
    assert!(mean.abs() < 0.05, "unbiased: {mean}");
    assert_eq!(f32_to_i16(0.0), 0);
    assert_eq!(f32_to_i16(1.0), 32_767);
}

#[inline]
fn f32_to_i24(s: f32) -> i32 {
    (s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32
}

/// High-quality 4-point Catmull-Rom cubic stereo resampler with simple anti-alias box prefilter when downsampling.
pub fn resample_stereo(samples: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    resample_interleaved(samples, 2, src_rate, dst_rate)
}

/// [`resample_stereo`] for `ch` interleaved channels.
pub fn resample_interleaved(samples: &[f32], ch: usize, src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if src_rate == dst_rate || samples.is_empty() || ch == 0 {
        return samples.to_vec();
    }
    let in_frames = samples.len() / ch;
    let out_frames = ((in_frames as u64 * dst_rate as u64).div_ceil(src_rate as u64)).max(1) as usize;
    let step = src_rate as f64 / dst_rate as f64;

    // Anti-alias pre-lowpass when downsampling by > 1.25x (e.g. 88.2 / 96 / 176.4 kHz DSD -> 48 kHz)
    let src: std::borrow::Cow<'_, [f32]> = if src_rate > dst_rate + dst_rate / 4 {
        let radius = ((src_rate as usize) / (dst_rate as usize * 2)).clamp(1, 4);
        let mut filt = vec![0.0f32; samples.len()];
        let inv = 1.0 / (2 * radius + 1) as f32;
        for i in 0..in_frames {
            for c in 0..ch {
                let mut acc = 0.0f32;
                for d in -(radius as isize)..=(radius as isize) {
                    let idx = (i as isize + d).clamp(0, in_frames as isize - 1) as usize;
                    acc += samples[idx * ch + c];
                }
                filt[i * ch + c] = acc * inv;
            }
        }
        std::borrow::Cow::Owned(filt)
    } else {
        std::borrow::Cow::Borrowed(samples)
    };

    let sample_at = |idx: isize, c: usize| -> f32 {
        let clamped = idx.clamp(0, in_frames as isize - 1) as usize;
        src[clamped * ch + c]
    };

    let mut out = Vec::with_capacity(out_frames * ch);
    for o in 0..out_frames {
        let pos = o as f64 * step;
        let idx = pos.floor() as isize;
        let t = (pos - idx as f64) as f32;
        for c in 0..ch {
            let p0 = sample_at(idx - 1, c);
            let p1 = sample_at(idx, c);
            let p2 = sample_at(idx + 1, c);
            let p3 = sample_at(idx + 2, c);
            let a = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
            let b = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
            let c = -0.5 * p0 + 0.5 * p2;
            let val = ((a * t + b) * t + c) * t + p1;
            out.push(val.clamp(-1.0, 1.0));
        }
    }
    out
}

/// Builds a compact ID3v2.3 tag (ISO-8859-1 when every character fits, else UTF-16LE with BOM) for MP3 and TTA.
fn build_id3v23(tags: &Tags) -> Vec<u8> {
    let mut frames = Vec::new();
    let mut add = |id: &[u8; 4], val: &str| {
        let val = val.trim();
        if val.is_empty() {
            return;
        }
        let latin1 = val.chars().all(|c| (c as u32) < 256);
        let mut payload = vec![u8::from(!latin1)]; // 0 ISO-8859-1, 1 UTF-16 with BOM
        if id == b"COMM" {
            // language, then an empty description in the same encoding
            payload.extend_from_slice(b"eng");
            payload.extend_from_slice(if latin1 { &[0] } else { &[0xFF, 0xFE, 0, 0] });
        }
        if latin1 {
            payload.extend(val.chars().map(|c| c as u8));
        } else {
            payload.extend_from_slice(&[0xFF, 0xFE]);
            for u in val.encode_utf16() {
                payload.extend_from_slice(&u.to_le_bytes());
            }
        }
        frames.extend_from_slice(id);
        frames.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frames.extend_from_slice(&[0, 0]);
        frames.extend_from_slice(&payload);
    };

    add(b"TIT2", &tags.title);
    add(b"TPE1", &tags.artist);
    add(b"TALB", &tags.album);
    add(b"TPE2", &tags.album_artist);
    add(b"TCON", &tags.genre);
    add(b"TCOM", &tags.composer);
    if tags.year > 0 {
        add(b"TYER", &tags.year.to_string());
    }
    if tags.track > 0 {
        add(b"TRCK", &tags.track.to_string());
    }
    add(b"COMM", &tags.comment);

    if frames.is_empty() {
        return Vec::new();
    }
    let len = frames.len() as u32;
    let synch = [
        ((len >> 21) & 0x7F) as u8,
        ((len >> 14) & 0x7F) as u8,
        ((len >> 7) & 0x7F) as u8,
        (len & 0x7F) as u8,
    ];
    let mut out = Vec::with_capacity(10 + frames.len());
    out.extend_from_slice(b"ID3\x03\x00\x00");
    out.extend_from_slice(&synch);
    out.extend_from_slice(&frames);
    out
}

// =============================================================================
// 1. MP3 Encoder (`mp3lame-encoder` + ID3v2.3 + LAME Gapless Frame)
// =============================================================================

#[cfg(any(feature = "mp3", feature = "mp3-pure"))]
fn nearest_mp3_rate(rate: u32) -> u32 {
    const VALID: [u32; 9] = [8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000];
    if VALID.contains(&rate) {
        rate
    } else if rate > 48_000 {
        if rate.is_multiple_of(44_100) { 44_100 } else { 48_000 }
    } else {
        *VALID.iter().min_by_key(|&&v| v.abs_diff(rate)).unwrap_or(&44_100)
    }
}

#[cfg(feature = "mp3")]
fn encode_mp3(
    samples: &[f32],
    rate: u32,
    tags: &Tags,
    dst: &Path,
    kbps: u32,
    progress: Option<&dyn Fn(f32)>,
) -> Result<(), String> {
    let mp3_rate = nearest_mp3_rate(rate);
    let resampled;
    let pcm = if mp3_rate != rate {
        resampled = resample_stereo(samples, rate, mp3_rate);
        &resampled[..]
    } else {
        samples
    };

    let brate = match kbps {
        0..=140 => Bitrate::Kbps128,
        141..=176 => Bitrate::Kbps160,
        177..=210 => Bitrate::Kbps192,
        211..=240 => Bitrate::Kbps224,
        241..=288 => Bitrate::Kbps256,
        _ => Bitrate::Kbps320,
    };

    let mut enc = LameBuilder::new()
        .ok_or_else(|| "failed to initialize LAME MP3 encoder".to_string())?
        .with_num_channels(2)
        .map_err(|e| e.to_string())?
        .with_sample_rate(mp3_rate)
        .map_err(|e| e.to_string())?
        .with_brate(brate)
        .map_err(|e| e.to_string())?
        .with_quality(Quality::Best)
        .map_err(|e| e.to_string())?
        .with_to_write_vbr_tag(true)
        .map_err(|e| e.to_string())?
        .build()
        .map_err(|e| e.to_string())?;

    let total_frames = pcm.len() / 2;
    let mut mp3_audio = Vec::with_capacity(mp3lame_encoder::max_required_buffer_size(total_frames));
    const CHUNK_FRAMES: usize = 8192;
    let mut left = Vec::with_capacity(CHUNK_FRAMES);
    let mut right = Vec::with_capacity(CHUNK_FRAMES);

    for (chunk_idx, block) in pcm.chunks(CHUNK_FRAMES * 2).enumerate() {
        left.clear();
        right.clear();
        for &[l, r] in block.as_chunks::<2>().0 {
            left.push(f32_to_i16(l));
            right.push(f32_to_i16(r));
        }
        mp3_audio.reserve(mp3lame_encoder::max_required_buffer_size(left.len()));
        enc.encode_to_vec(DualPcm { left: &left, right: &right }, &mut mp3_audio)
            .map_err(|e| e.to_string())?;
        if let Some(cb) = progress {
            let done = ((chunk_idx + 1) * CHUNK_FRAMES).min(total_frames) as f32 / total_frames.max(1) as f32;
            cb(0.50 + done * 0.45);
        }
    }

    mp3_audio.reserve(16_384);
    enc.flush_to_vec::<FlushGap>(&mut mp3_audio).map_err(|e| e.to_string())?;

    // `lame_tag_encode_to_vec` generates the standalone Xing/Info + LAME gapless delay/padding frame
    // to be inserted between the ID3v2 header and the first encoded MP3 audio frame.
    let mut lame_frame = Vec::with_capacity(enc.lame_tag_size().max(1024));
    let _ = enc.lame_tag_encode_to_vec(&mut lame_frame);

    let id3 = build_id3v23(tags);
    let mut out = BufWriter::new(File::create(dst).map_err(|e| e.to_string())?);
    if !id3.is_empty() {
        out.write_all(&id3).map_err(|e| e.to_string())?;
    }
    if !lame_frame.is_empty() {
        out.write_all(&lame_frame).map_err(|e| e.to_string())?;
    }
    out.write_all(&mp3_audio).map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())
}

// =============================================================================
// 1b. MP3 Encoder, pure Rust (`rusty_mp3`, feature `mp3-pure`) + ID3v2.3
// =============================================================================

/// Layer III bitrates (kbps) by header index: MPEG-1, and MPEG-2 / 2.5.
#[cfg(feature = "mp3-pure")]
const MP3_KBPS_V1: [u32; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
#[cfg(feature = "mp3-pure")]
const MP3_KBPS_LSF: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];

/// The rate `rate` is coded at for `kbps`: the nearest MP3 rate when it has that bitrate; else 16 kHz (or the
/// MPEG-2.5 rate below) for the speech bitrates only MPEG-2 / 2.5 have, or 32 kHz for the ones only MPEG-1 has.
#[cfg(feature = "mp3-pure")]
fn mp3_pure_rate(rate: u32, kbps: u32) -> Result<u32, String> {
    let r = nearest_mp3_rate(rate);
    let table = if r >= 32_000 { &MP3_KBPS_V1 } else { &MP3_KBPS_LSF };
    if table[1..].contains(&kbps) {
        Ok(r)
    } else if MP3_KBPS_LSF[1..].contains(&kbps) {
        Ok(r.min(16_000))
    } else if MP3_KBPS_V1[1..].contains(&kbps) {
        Ok(32_000)
    } else {
        Err(format!("{kbps} kbps is not an MP3 bitrate"))
    }
}

/// CBR `kbps` (total), mono or stereo; ID3v2.3 tag, then the encoder's Info (gapless) frame and the audio.
#[cfg(feature = "mp3-pure")]
fn encode_mp3_pure(
    samples: &[f32],
    ch: u16,
    rate: u32,
    tags: &Tags,
    dst: &Path,
    kbps: u32,
    progress: Option<&dyn Fn(f32)>,
) -> Result<(), String> {
    let to = mp3_pure_rate(rate, kbps)?;
    let resampled;
    let pcm = if to != rate {
        resampled = resample_interleaved(samples, ch as usize, rate, to);
        &resampled[..]
    } else {
        samples
    };
    let mut enc = rusty_mp3::Mp3Encoder::new(rusty_mp3::Mp3EncoderConfig { bitrate_kbps: kbps, vbr_quality: None });
    enc.push_pcm_f32(pcm, ch, to).map_err(|e| format!("MP3: {e:?}"))?;
    enc.finish();
    let mut audio = Vec::new();
    while let Ok(p) = enc.next_packet() {
        audio.extend_from_slice(&p);
    }
    if let Some(cb) = progress {
        cb(0.95);
    }
    // every audio frame carries the bitrate asked for, never a quiet step up; the first frame is the Info frame,
    // sized to its data, so it is skipped
    if let Some(b) = mp3_frame_kbps(&audio).into_iter().skip(1).find(|&b| b != kbps) {
        return Err(format!("MP3: {b} kbps instead of {kbps}"));
    }
    let mut out = BufWriter::new(File::create(dst).map_err(|e| e.to_string())?);
    out.write_all(&build_id3v23(tags)).map_err(|e| e.to_string())?;
    out.write_all(&audio).map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())
}

/// The bitrate of each frame, walking the Layer III frame chain.
#[cfg(feature = "mp3-pure")]
fn mp3_frame_kbps(b: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(h) = b.get(i..i + 4).filter(|h| h[0] == 0xFF && h[1] & 0xE0 == 0xE0) {
        let (v1, rates) = match h[1] >> 3 & 3 {
            3 => (true, [44_100, 48_000, 32_000]),
            2 => (false, [22_050, 24_000, 16_000]),
            0 => (false, [11_025, 12_000, 8_000]),
            _ => break,
        };
        let Some(&rate) = rates.get((h[2] >> 2 & 3) as usize) else { break };
        let kbps = if v1 { MP3_KBPS_V1 } else { MP3_KBPS_LSF }.get((h[2] >> 4) as usize).copied().unwrap_or(0);
        if kbps == 0 {
            break;
        }
        out.push(kbps);
        let k = if v1 { 144_000 } else { 72_000 };
        i += (k * kbps / rate + (h[2] >> 1 & 1) as u32) as usize;
    }
    out
}

// =============================================================================
// 2. Ogg Opus (`.opus`, `.ogg`) & Apple CAF Opus (`.caf`) via `opus-pure`
// =============================================================================

const OPUS_ENC_RATE: u32 = 48_000;
const OPUS_FRAME: usize = 960; // 20 ms at 48 kHz

fn build_opus_tags(tags: &Tags) -> OpusTags {
    let mut ot = OpusTags::new();
    let mut add = |k: &str, v: &str| {
        let v = v.trim();
        if !v.is_empty() {
            let _ = ot.push(k, v);
        }
    };
    add("TITLE", &tags.title);
    add("ARTIST", &tags.artist);
    add("ALBUM", &tags.album);
    add("ALBUMARTIST", &tags.album_artist);
    add("GENRE", &tags.genre);
    add("COMPOSER", &tags.composer);
    add("LYRICS", &tags.lyrics);
    if tags.rating > 0 {
        add("RATING", &(tags.rating as u32 * 20).to_string());
    }
    if tags.year > 0 {
        add("DATE", &tags.year.to_string());
    }
    if tags.track > 0 {
        add("TRACKNUMBER", &tags.track.to_string());
    }
    add("COMMENT", &tags.comment);
    for (k, v) in &tags.extra {
        add(k, v);
    }
    ot
}

/// The rates Opus codes natively; input at any other rate is resampled to 48 kHz.
const OPUS_RATES: [u32; 5] = [8_000, 12_000, 16_000, 24_000, 48_000];

fn encode_ogg_opus(
    samples: &[f32],
    ch: u16,
    rate: u32,
    tags: &Tags,
    dst: &Path,
    kbps: u32,
    progress: Option<&dyn Fn(f32)>,
) -> Result<(), String> {
    let chn = ch as usize;
    let enc_rate = if OPUS_RATES.contains(&rate) { rate } else { OPUS_ENC_RATE };
    let resampled;
    let pcm = if enc_rate != rate {
        resampled = resample_interleaved(samples, chn, rate, enc_rate);
        &resampled[..]
    } else {
        samples
    };

    let audio_frames = pcm.len() / chn;
    // at speech bitrates, VOIP mode with a voice signal hint, as libopus advises
    let voice = kbps <= 24 * ch as u32;
    let app = if voice { Application::Voip } else { Application::Audio };
    let mut enc = OpusEncoder::new(enc_rate as i32, chn, app).map_err(|e| e.to_string())?;
    enc.bitrate_bps = (kbps.clamp(6, 510) * 1000) as i32;
    if voice {
        enc.signal_type = Some(Signal::Voice);
    }
    let frame = enc_rate as usize / 50; // 20 ms
    let lookahead = enc.lookahead(); // samples at `enc_rate`

    let head = OpusHead::for_encoder(&enc, rate);
    let pre_skip = head.pre_skip as u64; // 48 kHz samples
    let mut writer = OggOpusWriter::with_tags(
        BufWriter::new(File::create(dst).map_err(|e| e.to_string())?),
        head,
        build_opus_tags(tags),
    )
    .map_err(|e| e.to_string())?;

    // Pad trailing silence by the lookahead + remainder to whole frames so the encoder flushes all real audio;
    // granule positions are always 48 kHz samples.
    let n_packets = (audio_frames + lookahead).div_ceil(frame).max(1);
    let final_granule = pre_skip + audio_frames as u64 * u64::from(OPUS_ENC_RATE / enc_rate);

    let mut frame_buf = vec![0.0f32; frame * chn];
    let mut pkt_buf = vec![0u8; MAX_PACKET_BYTES];

    for pkt_i in 0..n_packets {
        let start_frame = pkt_i * frame;
        frame_buf.fill(0.0);
        if start_frame < audio_frames {
            let copy_frames = frame.min(audio_frames - start_frame);
            frame_buf[..copy_frames * chn].copy_from_slice(&pcm[start_frame * chn..(start_frame + copy_frames) * chn]);
        }
        let n = enc.encode(&frame_buf, frame, &mut pkt_buf).map_err(|e| e.to_string())?;
        if pkt_i + 1 == n_packets {
            let dur = final_granule.saturating_sub(writer.granule() as u64) as u32;
            writer.write_packet_with_duration(&pkt_buf[..n], dur).map_err(|e| e.to_string())?;
        } else {
            writer.write_packet(&pkt_buf[..n]).map_err(|e| e.to_string())?;
        }
        if pkt_i % 64 == 0
            && let Some(cb) = progress
        {
            cb(0.50 + (pkt_i as f32 / n_packets as f32) * 0.46);
        }
    }
    let mut out = writer.finish().map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())
}

fn encode_caf_opus(
    samples: &[f32],
    rate: u32,
    dst: &Path,
    kbps: u32,
    progress: Option<&dyn Fn(f32)>,
) -> Result<(), String> {
    let resampled;
    let pcm48 = if rate != OPUS_ENC_RATE {
        resampled = resample_stereo(samples, rate, OPUS_ENC_RATE);
        &resampled[..]
    } else {
        samples
    };

    let audio_frames = pcm48.len() / 2;
    let mut enc = OpusEncoder::new(OPUS_ENC_RATE as i32, 2, Application::Audio).map_err(|e| e.to_string())?;
    enc.bitrate_bps = (kbps.clamp(32, 510) * 1000) as i32;

    let head = OpusHead::for_encoder(&enc, rate);
    let pre_skip = head.pre_skip as usize;
    let mut writer = CafOpusWriter::new(
        BufWriter::new(File::create(dst).map_err(|e| e.to_string())?),
        head,
    )
    .map_err(|e| e.to_string())?;

    let needed = audio_frames + pre_skip;
    let n_packets = needed.div_ceil(OPUS_FRAME).max(1);
    let final_granule = (audio_frames + pre_skip) as u64;

    let mut frame_buf = [0.0f32; OPUS_FRAME * 2];
    let mut pkt_buf = vec![0u8; MAX_PACKET_BYTES];

    for pkt_i in 0..n_packets {
        let start_frame = pkt_i * OPUS_FRAME;
        frame_buf.fill(0.0);
        if start_frame < audio_frames {
            let copy_frames = OPUS_FRAME.min(audio_frames - start_frame);
            frame_buf[..copy_frames * 2].copy_from_slice(&pcm48[start_frame * 2..(start_frame + copy_frames) * 2]);
        }
        let n = enc.encode(&frame_buf, OPUS_FRAME, &mut pkt_buf).map_err(|e| e.to_string())?;
        if pkt_i + 1 == n_packets {
            let dur = final_granule.saturating_sub(writer.granule() as u64) as u32;
            writer.write_packet_with_duration(&pkt_buf[..n], dur).map_err(|e| e.to_string())?;
        } else {
            writer.write_packet(&pkt_buf[..n]).map_err(|e| e.to_string())?;
        }
        if pkt_i % 64 == 0
            && let Some(cb) = progress
        {
            cb(0.50 + (pkt_i as f32 / n_packets as f32) * 0.46);
        }
    }
    let mut out = writer.finish().map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())
}

// =============================================================================
// 3. Pure-Rust FLAC Lossless Encoder (`flacenc` + `VORBIS_COMMENT` Block)
// =============================================================================

fn build_vorbis_comment_payload(tags: &Tags) -> Vec<u8> {
    let mut entries = Vec::new();
    let mut push = |k: &str, v: &str| {
        let v = v.trim();
        if !v.is_empty() {
            entries.push(format!("{k}={v}"));
        }
    };
    push("TITLE", &tags.title);
    push("ARTIST", &tags.artist);
    push("ALBUM", &tags.album);
    push("ALBUMARTIST", &tags.album_artist);
    push("GENRE", &tags.genre);
    push("COMPOSER", &tags.composer);
    push("LYRICS", &tags.lyrics);
    if tags.rating > 0 {
        push("RATING", &(tags.rating as u32 * 20).to_string()); // 0–100, as MusicBee writes it
    }
    if tags.year > 0 {
        push("DATE", &tags.year.to_string());
    }
    if tags.track > 0 {
        push("TRACKNUMBER", &tags.track.to_string());
    }
    push("COMMENT", &tags.comment);
    for (k, v) in &tags.extra {
        push(k, v);
    }
    if entries.is_empty() {
        return Vec::new();
    }

    let vendor = b"flacenc 0.5.1";
    let mut body = Vec::new();
    body.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    body.extend_from_slice(vendor);
    body.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for e in &entries {
        body.extend_from_slice(&(e.len() as u32).to_le_bytes());
        body.extend_from_slice(e.as_bytes());
    }
    body
}

fn encode_flac(
    samples: &[f32],
    ch: u16,
    rate: u32,
    tags: &Tags,
    dst: &Path,
    progress: Option<&dyn Fn(f32)>,
) -> Result<(), String> {
    let pcm_i32: Vec<i32> = samples.iter().map(|&s| i32::from(f32_to_i16(s))).collect();
    let cfg = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|e| format!("FLAC config error: {e:?}"))?;
    let src = flacenc::source::MemSource::from_samples(&pcm_i32, ch as usize, 16, rate as usize);
    let stream = flacenc::encode_with_fixed_block_size(&cfg, src, cfg.block_size)
        .map_err(|e| format!("FLAC encode failed: {e}"))?;

    if let Some(cb) = progress {
        cb(0.88);
    }

    let mut sink = flacenc::bitsink::ByteSink::new();
    stream.write(&mut sink).map_err(|e| format!("FLAC sink failed: {e}"))?;
    let mut raw = sink.into_inner();
    // RFC 9639 §8.1.1: for fixed-blocksize streams, `min_block_size` excludes the final short block
    // and equals `max_block_size` so strict decoders (Symphonia, libFLAC) match `BlockSequence::ByFrame`.
    if raw.len() >= 42 && &raw[..4] == b"fLaC" && (raw[4] & 0x7F) == 0 {
        raw[8] = raw[10];
        raw[9] = raw[11];
    }

    let vc = build_vorbis_comment_payload(tags);
    let mut f = BufWriter::new(File::create(dst).map_err(|e| e.to_string())?);
    if !vc.is_empty() && vc.len() < 0xFF_FFFF && raw.len() >= 42 && &raw[..4] == b"fLaC" {
        // Walk metadata blocks to locate the final metadata block header so we can clear its `is_last` bit
        // and append our `VORBIS_COMMENT` block (type 4, `is_last = 1`) ahead of the audio frames.
        let mut pos = 4usize;
        let mut last_hdr_pos = None;
        while pos + 4 <= raw.len() {
            let hdr = raw[pos];
            let is_last = (hdr & 0x80) != 0;
            let blen = ((raw[pos + 1] as usize) << 16) | ((raw[pos + 2] as usize) << 8) | (raw[pos + 3] as usize);
            if pos + 4 + blen > raw.len() {
                break;
            }
            if is_last {
                last_hdr_pos = Some((pos, pos + 4 + blen));
                break;
            }
            pos += 4 + blen;
        }

        if let Some((hdr_off, audio_off)) = last_hdr_pos {
            let mut prefix = raw[..audio_off].to_vec();
            prefix[hdr_off] &= 0x7F; // more metadata follows
            f.write_all(&prefix).map_err(|e| e.to_string())?;
            let vc_len = vc.len();
            f.write_all(&[0x84, ((vc_len >> 16) & 0xFF) as u8, ((vc_len >> 8) & 0xFF) as u8, (vc_len & 0xFF) as u8])
                .map_err(|e| e.to_string())?;
            f.write_all(&vc).map_err(|e| e.to_string())?;
            f.write_all(&raw[audio_off..]).map_err(|e| e.to_string())?;
            return f.flush().map_err(|e| e.to_string());
        }
    }

    f.write_all(&raw).map_err(|e| e.to_string())?;
    f.flush().map_err(|e| e.to_string())
}

// =============================================================================
// 4. Pure-Rust M4A Apple Lossless (`.m4a` ALAC + ISO-BMFF MP4 Container)
// =============================================================================

const ALAC_FRAME_LEN: usize = 4096;
const ALAC_PB: u32 = 40;
const ALAC_MB: u32 = 10;
const ALAC_KB: u32 = 14;

struct MsbBitWriter {
    buf: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl MsbBitWriter {
    fn with_capacity(cap: usize) -> Self {
        Self { buf: Vec::with_capacity(cap), acc: 0, bits: 0 }
    }

    #[inline]
    fn write_bits(&mut self, val: u32, n: u32) {
        if n == 0 {
            return;
        }
        let mask = if n == 32 { u32::MAX as u64 } else { (1u64 << n) - 1 };
        self.acc = (self.acc << n) | ((val as u64) & mask);
        self.bits += n;
        while self.bits >= 8 {
            self.bits -= 8;
            self.buf.push(((self.acc >> self.bits) & 0xFF) as u8);
        }
    }

    #[inline]
    fn write_signed(&mut self, val: i32, n: u32) {
        self.write_bits(val as u32, n);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.buf.push(((self.acc << (8 - self.bits)) & 0xFF) as u8);
            self.bits = 0;
        }
        self.buf
    }
}

#[inline]
fn alac_lg3a(val: u32) -> u32 {
    31 - ((val >> 9) + 3).leading_zeros()
}

#[inline]
fn alac_signed_to_rice(s: i32) -> u32 {
    if s >= 0 {
        (s as u32) << 1
    } else {
        (((-s) as u32) << 1) - 1
    }
}

#[inline]
fn alac_clip_msbs(val: i32, num_clip_bits: u32) -> i32 {
    (val << num_clip_bits) >> num_clip_bits
}

fn write_alac_rice(bw: &mut MsbBitWriter, val: u32, k: u32, fallback_bits: u32) {
    if k == 0 {
        if val == 0 {
            bw.write_bits(0, 1);
        } else {
            bw.write_bits(0x1FF, 9);
            bw.write_bits(val, fallback_bits);
        }
    } else if k == 1 {
        if val <= 8 {
            bw.write_bits((1u32 << (val + 1)) - 2, val + 1);
        } else {
            bw.write_bits(0x1FF, 9);
            bw.write_bits(val, fallback_bits);
        }
    } else {
        let m = (1u32 << k) - 1;
        let prefix = val / m;
        let rem = val % m;
        if prefix <= 8 {
            bw.write_bits((1u32 << (prefix + 1)) - 2, prefix + 1);
            if rem == 0 {
                bw.write_bits(0, k - 1);
            } else {
                bw.write_bits(rem + 1, k);
            }
        } else {
            bw.write_bits(0x1FF, 9);
            bw.write_bits(val, fallback_bits);
        }
    }
}

/// Computes 4th-order adaptive LMS predictor residuals for one ALAC channel, matching Apple/Symphonia's `predict()`.
fn alac_predict_encode(samples: &[i32], pred_bits: u32, init_coeffs: [i16; 4], shift: u32) -> Vec<i32> {
    let n = samples.len();
    let mut res = vec![0i32; n];
    if n == 0 {
        return res;
    }
    let clip = 32 - pred_bits;
    res[0] = samples[0];
    let order = 4usize;
    for i in 1..(1 + order).min(n) {
        res[i] = alac_clip_msbs(samples[i].wrapping_sub(samples[i - 1]), clip);
    }
    let mut coeffs = [
        i32::from(init_coeffs[0]),
        i32::from(init_coeffs[1]),
        i32::from(init_coeffs[2]),
        i32::from(init_coeffs[3]),
    ];
    for i in (1 + order)..n {
        let past0 = samples[i - order - 1];
        let sum = coeffs
            .iter()
            .rev()
            .zip(&samples[i - order..i])
            .map(|(&c, &s)| c.wrapping_mul(s - past0))
            .fold(0i32, |acc, v| acc.wrapping_add(v));
        let pred_delta = (sum + ((1 << shift) >> 1)) >> shift;
        let predicted = alac_clip_msbs(past0.wrapping_add(pred_delta), clip);
        let r_val = alac_clip_msbs(samples[i].wrapping_sub(predicted), clip);
        res[i] = r_val;

        let mut r_adapt = r_val;
        if r_adapt > 0 {
            for (j, (coeff, &s)) in coeffs.iter_mut().rev().zip(&samples[i - order..i]).enumerate() {
                let val = past0 - s;
                let sign = val.signum();
                *coeff -= sign;
                r_adapt -= (1 + j as i32) * ((sign * val) >> shift);
                if r_adapt <= 0 {
                    break;
                }
            }
        } else if r_adapt < 0 {
            for (j, (coeff, &s)) in coeffs.iter_mut().rev().zip(&samples[i - order..i]).enumerate() {
                let val = past0 - s;
                let sign = val.signum();
                *coeff += sign;
                r_adapt -= (1 + j as i32) * ((-sign * val) >> shift);
                if r_adapt >= 0 {
                    break;
                }
            }
        }
    }
    res
}

fn alac_write_residuals(bw: &mut MsbBitWriter, residuals: &[i32], pred_bits: u32) {
    let pb_factor = (4 * ALAC_PB) >> 2; // pb_factor_idx = 4 -> pb
    let mut mb = ALAC_MB;
    let mut sign_toggle = 0u32;
    let mut i = 0usize;
    while i < residuals.len() {
        let k = alac_lg3a(mb).min(ALAC_KB);
        let raw_val = alac_signed_to_rice(residuals[i]);
        let coded_val = raw_val - sign_toggle;
        write_alac_rice(bw, coded_val, k, pred_bits);

        if raw_val > 0xFFFF {
            mb = 0xFFFF;
        } else {
            mb -= (pb_factor * mb) >> 9;
            mb += pb_factor * raw_val;
        }
        sign_toggle = 0;

        if mb < 128 && i + 1 < residuals.len() {
            let zk = (mb.leading_zeros() - 24 + ((mb + 16) >> 6)).min(ALAC_KB);
            let mut zeros = 0u32;
            while (i + 1 + zeros as usize) < residuals.len()
                && residuals[i + 1 + zeros as usize] == 0
                && zeros < 0xFFFF
            {
                zeros += 1;
            }
            write_alac_rice(bw, zeros, zk, 16);
            if zeros < 0xFFFF {
                sign_toggle = 1;
            }
            mb = 0;
            i += zeros as usize;
        }
        i += 1;
    }
}

fn encode_alac_cpe_packet(stereo_i16: &[[i16; 2]]) -> Vec<u8> {
    let n = stereo_i16.len();
    let partial = n != ALAC_FRAME_LEN;

    // Build uncompressed packet as upper-bound fallback (guarantees white noise never bloats).
    let mut raw_bw = MsbBitWriter::with_capacity(n * 4 + 12);
    raw_bw.write_bits(1, 3); // ALAC_ELEM_TAG_CPE
    raw_bw.write_bits(0, 4); // elem_instance_tag
    raw_bw.write_bits(0, 12); // unused = 0
    raw_bw.write_bits(u32::from(partial), 1);
    raw_bw.write_bits(0, 2); // shift = 0
    raw_bw.write_bits(1, 1); // is_uncompressed = 1
    if partial {
        raw_bw.write_bits(n as u32, 32);
    }
    for &[l, r] in stereo_i16 {
        raw_bw.write_signed(i32::from(l), 16);
        raw_bw.write_signed(i32::from(r), 16);
    }
    raw_bw.write_bits(7, 3); // ALAC_ELEM_TAG_END
    let raw_pkt = raw_bw.finish();

    if n < 8 {
        return raw_pkt;
    }

    // Compressed CPE packet with Mid-Side decorrelation (`shift = 1, weight = 1`: mid = (L+R)/2, side = L-R)
    // and 4th-order adaptive LMS predictor (`pred_bits = 17` for 16-bit CPE).
    let pred_bits = 17u32;
    let mut ch0 = Vec::with_capacity(n);
    let mut ch1 = Vec::with_capacity(n);
    for &[l, r] in stereo_i16 {
        let (li, ri) = (i32::from(l), i32::from(r));
        let side = li - ri;
        let mid = ri + (side >> 1);
        ch0.push(mid);
        ch1.push(side);
    }

    let init_coeffs: [i16; 4] = [704, -384, 128, 0];
    let lpc_shift = 9u32;
    let res0 = alac_predict_encode(&ch0, pred_bits, init_coeffs, lpc_shift);
    let res1 = alac_predict_encode(&ch1, pred_bits, init_coeffs, lpc_shift);

    let mut cmp_bw = MsbBitWriter::with_capacity(n * 3);
    cmp_bw.write_bits(1, 3); // ALAC_ELEM_TAG_CPE
    cmp_bw.write_bits(0, 4); // elem_instance_tag
    cmp_bw.write_bits(0, 12); // unused
    cmp_bw.write_bits(u32::from(partial), 1);
    cmp_bw.write_bits(0, 2); // tail shift = 0
    cmp_bw.write_bits(0, 1); // is_uncompressed = 0
    if partial {
        cmp_bw.write_bits(n as u32, 32);
    }
    cmp_bw.write_bits(1, 8); // mid_side_shift = 1
    cmp_bw.write_signed(1, 8); // mid_side_weight = 1

    for _ in 0..2 {
        cmp_bw.write_bits(0, 4); // mode = 0
        cmp_bw.write_bits(lpc_shift, 4); // shift = 9
        cmp_bw.write_bits(4, 3); // pb_factor_idx = 4 -> pb_factor = pb
        cmp_bw.write_bits(4, 5); // lpc_order = 4
        for &c in &init_coeffs {
            cmp_bw.write_signed(i32::from(c), 16);
        }
    }

    alac_write_residuals(&mut cmp_bw, &res0, pred_bits);
    alac_write_residuals(&mut cmp_bw, &res1, pred_bits);
    cmp_bw.write_bits(7, 3); // ALAC_ELEM_TAG_END
    let cmp_pkt = cmp_bw.finish();

    if cmp_pkt.len() < raw_pkt.len() { cmp_pkt } else { raw_pkt }
}

fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let sz = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(sz as usize);
    out.extend_from_slice(&sz.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

fn build_mp4_ilst(tags: &Tags) -> Vec<u8> {
    let mut items = Vec::new();
    let mut push_utf8 = |atom: &[u8; 4], val: &str| {
        let val = val.trim();
        if val.is_empty() {
            return;
        }
        let mut data = Vec::with_capacity(8 + val.len());
        data.extend_from_slice(&1u32.to_be_bytes()); // type 1 = UTF-8
        data.extend_from_slice(&0u32.to_be_bytes()); // locale = 0
        data.extend_from_slice(val.as_bytes());
        let data_box = mp4_box(b"data", &data);
        items.extend_from_slice(&mp4_box(atom, &data_box));
    };

    push_utf8(b"\xa9nam", &tags.title);
    push_utf8(b"\xa9ART", &tags.artist);
    push_utf8(b"\xa9alb", &tags.album);
    push_utf8(b"aART", &tags.album_artist);
    push_utf8(b"\xa9gen", &tags.genre);
    push_utf8(b"\xa9wrt", &tags.composer);
    if tags.year > 0 {
        push_utf8(b"\xa9day", &tags.year.to_string());
    }
    if tags.track > 0 {
        let mut trk = [0u8; 16];
        trk[3] = 0; // type 0 = implicit binary
        trk[10..12].copy_from_slice(&(tags.track as u16).to_be_bytes());
        let data_box = mp4_box(b"data", &trk);
        items.extend_from_slice(&mp4_box(b"trkn", &data_box));
    }
    if items.is_empty() {
        return Vec::new();
    }
    let ilst = mp4_box(b"ilst", &items);
    let mut hdlr = vec![0u8; 25];
    hdlr[8..12].copy_from_slice(b"mdir");
    hdlr[12..16].copy_from_slice(b"appl");
    let hdlr_box = mp4_box(b"hdlr", &hdlr);
    let mut meta_body = Vec::with_capacity(4 + hdlr_box.len() + ilst.len());
    meta_body.extend_from_slice(&0u32.to_be_bytes()); // full-box version/flags
    meta_body.extend_from_slice(&hdlr_box);
    meta_body.extend_from_slice(&ilst);
    let meta = mp4_box(b"meta", &meta_body);
    mp4_box(b"udta", &meta)
}

fn encode_m4a_alac(
    samples: &[f32],
    rate: u32,
    tags: &Tags,
    dst: &Path,
    progress: Option<&dyn Fn(f32)>,
) -> Result<(), String> {
    let total_frames = samples.len() / 2;
    let stereo_i16: Vec<[i16; 2]> = samples
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[l, r]| [f32_to_i16(l), f32_to_i16(r)])
        .collect();

    let n_chunks = stereo_i16.len().div_ceil(ALAC_FRAME_LEN);
    let mut packets: Vec<Vec<u8>> = Vec::with_capacity(n_chunks);
    let mut pkt_frame_counts: Vec<u32> = Vec::with_capacity(n_chunks);
    let mut max_frame_bytes = 0u32;
    let mut total_pkt_bytes = 0u64;

    for (ci, chunk) in stereo_i16.chunks(ALAC_FRAME_LEN).enumerate() {
        let pkt = encode_alac_cpe_packet(chunk);
        max_frame_bytes = max_frame_bytes.max(pkt.len() as u32);
        total_pkt_bytes += pkt.len() as u64;
        pkt_frame_counts.push(chunk.len() as u32);
        packets.push(pkt);
        if ci % 16 == 0
            && let Some(cb) = progress
        {
            cb(0.50 + (ci as f32 / n_chunks.max(1) as f32) * 0.42);
        }
    }

    let avg_bitrate = if total_frames > 0 {
        ((total_pkt_bytes * 8 * rate as u64) / total_frames as u64).min(u32::MAX as u64) as u32
    } else {
        0
    };

    // Build `ftyp`
    let mut ftyp_body = Vec::with_capacity(20);
    ftyp_body.extend_from_slice(b"M4A ");
    ftyp_body.extend_from_slice(&0u32.to_be_bytes());
    ftyp_body.extend_from_slice(b"M4A mp42isom\0\0\0\0");
    let ftyp = mp4_box(b"ftyp", &ftyp_body);

    // Helper closure to build `moov` given `mdat_data_offset` (so `stco` chunk offsets are exact in 2 passes).
    let build_moov = |mdat_data_offset: u32| -> Vec<u8> {
        // `mvhd` (version 0, 100 bytes payload)
        let mut mvhd = vec![0u8; 100];
        mvhd[12..16].copy_from_slice(&rate.to_be_bytes());
        mvhd[16..20].copy_from_slice(&(total_frames as u32).to_be_bytes());
        mvhd[20..24].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
        mvhd[24..26].copy_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
        mvhd[36..40].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd[68..72].copy_from_slice(&0x4000_0000u32.to_be_bytes());
        mvhd[96..100].copy_from_slice(&2u32.to_be_bytes()); // next_track_ID
        let mvhd_box = mp4_box(b"mvhd", &mvhd);

        // `tkhd` (version 0, flags = 3 enabled+in_movie, 84 bytes payload)
        let mut tkhd = vec![0u8; 84];
        tkhd[3] = 3;
        tkhd[12..16].copy_from_slice(&1u32.to_be_bytes()); // track_ID = 1
        tkhd[20..24].copy_from_slice(&(total_frames as u32).to_be_bytes());
        tkhd[36..38].copy_from_slice(&0x0100u16.to_be_bytes()); // audio volume 1.0
        tkhd[40..44].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        tkhd[56..60].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        tkhd[72..76].copy_from_slice(&0x4000_0000u32.to_be_bytes());
        let tkhd_box = mp4_box(b"tkhd", &tkhd);

        // `mdhd` (version 0, 24 bytes payload)
        let mut mdhd = vec![0u8; 24];
        mdhd[12..16].copy_from_slice(&rate.to_be_bytes());
        mdhd[16..20].copy_from_slice(&(total_frames as u32).to_be_bytes());
        mdhd[20..22].copy_from_slice(&0x55C4u16.to_be_bytes()); // 'und'
        let mdhd_box = mp4_box(b"mdhd", &mdhd);

        // `hdlr` (audio `soun`)
        let mut hdlr = vec![0u8; 25];
        hdlr[8..12].copy_from_slice(b"soun");
        let hdlr_box = mp4_box(b"hdlr", &hdlr);

        // `smhd` + `dinf/dref`
        let smhd_box = mp4_box(b"smhd", &[0u8; 8]);
        let url_box = mp4_box(b"url ", &[0, 0, 0, 1]);
        let mut dref = Vec::with_capacity(8 + url_box.len());
        dref.extend_from_slice(&0u32.to_be_bytes());
        dref.extend_from_slice(&1u32.to_be_bytes());
        dref.extend_from_slice(&url_box);
        let dinf_box = mp4_box(b"dinf", &mp4_box(b"dref", &dref));

        // `stsd` -> `alac` AudioSampleEntry -> inner `alac` MagicCookie (4 + 24 = 28 bytes payload)
        let mut cookie = Vec::with_capacity(28);
        cookie.extend_from_slice(&0u32.to_be_bytes()); // version + flags = 0
        cookie.extend_from_slice(&(ALAC_FRAME_LEN as u32).to_be_bytes());
        cookie.push(0); // compatible_version = 0
        cookie.push(16); // bit_depth = 16
        cookie.push(ALAC_PB as u8);
        cookie.push(ALAC_MB as u8);
        cookie.push(ALAC_KB as u8);
        cookie.push(2); // num_channels = 2
        cookie.extend_from_slice(&255u16.to_be_bytes()); // max_run = 255
        cookie.extend_from_slice(&max_frame_bytes.to_be_bytes());
        cookie.extend_from_slice(&avg_bitrate.to_be_bytes());
        cookie.extend_from_slice(&rate.to_be_bytes());
        let inner_alac = mp4_box(b"alac", &cookie);

        let mut sample_entry = vec![0u8; 28];
        sample_entry[6..8].copy_from_slice(&1u16.to_be_bytes()); // data_reference_index = 1
        sample_entry[16..18].copy_from_slice(&2u16.to_be_bytes()); // channelcount = 2
        sample_entry[18..20].copy_from_slice(&16u16.to_be_bytes()); // samplesize = 16
        sample_entry[24..28].copy_from_slice(&((rate.min(65535)) << 16).to_be_bytes());
        sample_entry.extend_from_slice(&inner_alac);
        let alac_entry = mp4_box(b"alac", &sample_entry);

        let mut stsd = Vec::with_capacity(8 + alac_entry.len());
        stsd.extend_from_slice(&0u32.to_be_bytes());
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&alac_entry);
        let stsd_box = mp4_box(b"stsd", &stsd);

        // `stts` (run-length compressed sample durations)
        let mut stts_runs: Vec<(u32, u32)> = Vec::new();
        for &fc in &pkt_frame_counts {
            if let Some(last) = stts_runs.last_mut()
                && last.1 == fc
            {
                last.0 += 1;
            } else {
                stts_runs.push((1, fc));
            }
        }
        let mut stts = Vec::with_capacity(8 + stts_runs.len() * 8);
        stts.extend_from_slice(&0u32.to_be_bytes());
        stts.extend_from_slice(&(stts_runs.len() as u32).to_be_bytes());
        for (cnt, delta) in stts_runs {
            stts.extend_from_slice(&cnt.to_be_bytes());
            stts.extend_from_slice(&delta.to_be_bytes());
        }
        let stts_box = mp4_box(b"stts", &stts);

        // `stsc` (1 chunk containing all packets, or 1 packet per chunk; 1 packet per chunk makes seeking instant!)
        let mut stsc = Vec::with_capacity(20);
        stsc.extend_from_slice(&0u32.to_be_bytes());
        stsc.extend_from_slice(&1u32.to_be_bytes());
        stsc.extend_from_slice(&1u32.to_be_bytes()); // first_chunk = 1
        stsc.extend_from_slice(&1u32.to_be_bytes()); // samples_per_chunk = 1
        stsc.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index = 1
        let stsc_box = mp4_box(b"stsc", &stsc);

        // `stsz` + `stco`
        let mut stsz = Vec::with_capacity(12 + packets.len() * 4);
        stsz.extend_from_slice(&0u32.to_be_bytes());
        stsz.extend_from_slice(&0u32.to_be_bytes()); // variable sample sizes
        stsz.extend_from_slice(&(packets.len() as u32).to_be_bytes());
        let mut stco = Vec::with_capacity(8 + packets.len() * 4);
        stco.extend_from_slice(&0u32.to_be_bytes());
        stco.extend_from_slice(&(packets.len() as u32).to_be_bytes());

        let mut running_off = mdat_data_offset;
        for pkt in &packets {
            let plen = pkt.len() as u32;
            stsz.extend_from_slice(&plen.to_be_bytes());
            stco.extend_from_slice(&running_off.to_be_bytes());
            running_off = running_off.saturating_add(plen);
        }
        let stsz_box = mp4_box(b"stsz", &stsz);
        let stco_box = mp4_box(b"stco", &stco);

        let mut stbl_body = Vec::new();
        stbl_body.extend_from_slice(&stsd_box);
        stbl_body.extend_from_slice(&stts_box);
        stbl_body.extend_from_slice(&stsc_box);
        stbl_body.extend_from_slice(&stsz_box);
        stbl_body.extend_from_slice(&stco_box);
        let stbl_box = mp4_box(b"stbl", &stbl_body);

        let mut minf_body = Vec::new();
        minf_body.extend_from_slice(&smhd_box);
        minf_body.extend_from_slice(&dinf_box);
        minf_body.extend_from_slice(&stbl_box);
        let minf_box = mp4_box(b"minf", &minf_body);

        let mut mdia_body = Vec::new();
        mdia_body.extend_from_slice(&mdhd_box);
        mdia_body.extend_from_slice(&hdlr_box);
        mdia_body.extend_from_slice(&minf_box);
        let mdia_box = mp4_box(b"mdia", &mdia_body);

        let mut trak_body = Vec::new();
        trak_body.extend_from_slice(&tkhd_box);
        trak_body.extend_from_slice(&mdia_box);
        let trak_box = mp4_box(b"trak", &trak_body);

        let udta_box = build_mp4_ilst(tags);
        let mut moov_body = Vec::with_capacity(mvhd_box.len() + trak_box.len() + udta_box.len());
        moov_body.extend_from_slice(&mvhd_box);
        moov_body.extend_from_slice(&trak_box);
        moov_body.extend_from_slice(&udta_box);
        mp4_box(b"moov", &moov_body)
    };

    // Pass 1 computes exact `moov` byte length so fast-start `moov`-before-`mdat` `stco` offsets are exact!
    let dummy_moov = build_moov(0);
    let mdat_data_offset = (ftyp.len() + dummy_moov.len() + 8) as u32;
    let moov = build_moov(mdat_data_offset);

    let mut out = BufWriter::new(File::create(dst).map_err(|e| e.to_string())?);
    out.write_all(&ftyp).map_err(|e| e.to_string())?;
    out.write_all(&moov).map_err(|e| e.to_string())?;
    let mdat_size = (8 + total_pkt_bytes) as u32;
    out.write_all(&mdat_size.to_be_bytes()).map_err(|e| e.to_string())?;
    out.write_all(b"mdat").map_err(|e| e.to_string())?;
    for pkt in &packets {
        out.write_all(pkt).map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())
}

// =============================================================================
// 5. RIFF WAVE (16-bit PCM, 24-bit PCM, 32-bit IEEE Float + `LIST/INFO` Tags)
// =============================================================================

#[derive(Clone, Copy)]
enum WavDepth {
    Int16,
    Int24,
    Float32,
}

fn build_riff_info(tags: &Tags) -> Vec<u8> {
    let mut sub = Vec::new();
    let mut add = |id: &[u8; 4], val: &str| {
        let val = val.trim();
        if val.is_empty() {
            return;
        }
        let bytes = val.as_bytes();
        let sz = (bytes.len() + 1) as u32; // NUL-terminated
        sub.extend_from_slice(id);
        sub.extend_from_slice(&sz.to_le_bytes());
        sub.extend_from_slice(bytes);
        sub.push(0);
        if !sz.is_multiple_of(2) {
            sub.push(0);
        }
    };
    add(b"INAM", &tags.title);
    add(b"IART", &tags.artist);
    add(b"IPRD", &tags.album);
    add(b"IGNR", &tags.genre);
    if tags.year > 0 {
        add(b"ICRD", &tags.year.to_string());
    }
    if tags.track > 0 {
        add(b"ITRK", &tags.track.to_string());
    }
    if sub.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(12 + sub.len());
    out.extend_from_slice(b"LIST");
    out.extend_from_slice(&((4 + sub.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"INFO");
    out.extend_from_slice(&sub);
    out
}

fn encode_wav(samples: &[f32], rate: u32, tags: &Tags, dst: &Path, depth: WavDepth) -> Result<(), String> {
    let (fmt_tag, bits, bps): (u16, u16, u32) = match depth {
        WavDepth::Int16 => (0x0001, 16, 2),
        WavDepth::Int24 => (0x0001, 24, 3),
        WavDepth::Float32 => (0x0003, 32, 4),
    };
    let channels = 2u16;
    let block_align = channels * (bps as u16);
    let byte_rate = rate * u32::from(block_align);
    let data_bytes = (samples.len() as u64) * u64::from(bps);
    if data_bytes > u32::MAX as u64 - 256 {
        return Err("WAV exceeds 4 GiB RIFF limit".into());
    }
    let data_sz = data_bytes as u32;
    let info_chunk = build_riff_info(tags);
    let riff_sz = 4 + 24 + info_chunk.len() as u32 + 8 + data_sz + (data_sz & 1);

    let mut out = BufWriter::new(File::create(dst).map_err(|e| e.to_string())?);
    out.write_all(b"RIFF").map_err(|e| e.to_string())?;
    out.write_all(&riff_sz.to_le_bytes()).map_err(|e| e.to_string())?;
    out.write_all(b"WAVE").map_err(|e| e.to_string())?;

    out.write_all(b"fmt ").map_err(|e| e.to_string())?;
    out.write_all(&16u32.to_le_bytes()).map_err(|e| e.to_string())?;
    out.write_all(&fmt_tag.to_le_bytes()).map_err(|e| e.to_string())?;
    out.write_all(&channels.to_le_bytes()).map_err(|e| e.to_string())?;
    out.write_all(&rate.to_le_bytes()).map_err(|e| e.to_string())?;
    out.write_all(&byte_rate.to_le_bytes()).map_err(|e| e.to_string())?;
    out.write_all(&block_align.to_le_bytes()).map_err(|e| e.to_string())?;
    out.write_all(&bits.to_le_bytes()).map_err(|e| e.to_string())?;

    if !info_chunk.is_empty() {
        out.write_all(&info_chunk).map_err(|e| e.to_string())?;
    }

    out.write_all(b"data").map_err(|e| e.to_string())?;
    out.write_all(&data_sz.to_le_bytes()).map_err(|e| e.to_string())?;

    match depth {
        WavDepth::Int16 => {
            for &s in samples {
                out.write_all(&f32_to_i16(s).to_le_bytes()).map_err(|e| e.to_string())?;
            }
        }
        WavDepth::Int24 => {
            for &s in samples {
                let v = f32_to_i24(s).to_le_bytes();
                out.write_all(&[v[0], v[1], v[2]]).map_err(|e| e.to_string())?;
            }
        }
        WavDepth::Float32 => {
            for &s in samples {
                out.write_all(&s.clamp(-1.0, 1.0).to_le_bytes()).map_err(|e| e.to_string())?;
            }
        }
    }
    if (data_sz & 1) != 0 {
        out.write_all(&[0]).map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())
}

// =============================================================================
// 6. Apple `FORM/AIFF` (16-bit Big-Endian PCM + 80-bit IEEE Extended Sample Rate)
// =============================================================================

fn u32_to_ieee_extended80(rate: u32) -> [u8; 10] {
    if rate == 0 {
        return [0u8; 10];
    }
    let lz = rate.leading_zeros();
    let exp = (16383 + (31 - lz)) as u16;
    let mant = (rate as u64) << (32 + lz);
    let mut out = [0u8; 10];
    out[0..2].copy_from_slice(&exp.to_be_bytes());
    out[2..10].copy_from_slice(&mant.to_be_bytes());
    out
}

fn encode_aiff16(samples: &[f32], rate: u32, tags: &Tags, dst: &Path) -> Result<(), String> {
    let frames = (samples.len() / 2) as u32;
    let ssnd_payload_sz = 8 + frames * 4;

    let mut meta_chunks = Vec::new();
    let mut add_text = |id: &[u8; 4], val: &str| {
        let val = val.trim();
        if val.is_empty() {
            return;
        }
        let b = val.as_bytes();
        meta_chunks.extend_from_slice(id);
        meta_chunks.extend_from_slice(&(b.len() as u32).to_be_bytes());
        meta_chunks.extend_from_slice(b);
        if !b.len().is_multiple_of(2) {
            meta_chunks.push(0);
        }
    };
    add_text(b"NAME", &tags.title);
    add_text(b"AUTH", &tags.artist);
    add_text(b"ANNO", &tags.album);

    let form_sz = 4 + (8 + 18) + meta_chunks.len() as u32 + (8 + ssnd_payload_sz);
    let mut out = BufWriter::new(File::create(dst).map_err(|e| e.to_string())?);
    out.write_all(b"FORM").map_err(|e| e.to_string())?;
    out.write_all(&form_sz.to_be_bytes()).map_err(|e| e.to_string())?;
    out.write_all(b"AIFF").map_err(|e| e.to_string())?;

    // `COMM` chunk (18 bytes)
    out.write_all(b"COMM").map_err(|e| e.to_string())?;
    out.write_all(&18u32.to_be_bytes()).map_err(|e| e.to_string())?;
    out.write_all(&2u16.to_be_bytes()).map_err(|e| e.to_string())?; // numChannels = 2
    out.write_all(&frames.to_be_bytes()).map_err(|e| e.to_string())?;
    out.write_all(&16u16.to_be_bytes()).map_err(|e| e.to_string())?; // sampleSize = 16
    out.write_all(&u32_to_ieee_extended80(rate)).map_err(|e| e.to_string())?;

    if !meta_chunks.is_empty() {
        out.write_all(&meta_chunks).map_err(|e| e.to_string())?;
    }

    // `SSND` chunk
    out.write_all(b"SSND").map_err(|e| e.to_string())?;
    out.write_all(&ssnd_payload_sz.to_be_bytes()).map_err(|e| e.to_string())?;
    out.write_all(&0u32.to_be_bytes()).map_err(|e| e.to_string())?; // offset = 0
    out.write_all(&0u32.to_be_bytes()).map_err(|e| e.to_string())?; // blockSize = 0
    for &s in samples {
        out.write_all(&f32_to_i16(s).to_be_bytes()).map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())
}

// =============================================================================
// 7. Pure-Rust True Audio (`TTA1`, `.tta`) Lossless Encoder
// =============================================================================

/// Standard IEEE 802.3 CRC-32 (`0xEDB88320`) used by TTA1 header, seek table, and audio frames.
fn tta_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    crc ^ 0xFFFF_FFFF
}

struct LeBitWriter {
    buf: Vec<u8>,
    cache: u64,
    bits: u32,
}

impl LeBitWriter {
    fn new(cap: usize) -> Self {
        Self { buf: Vec::with_capacity(cap), cache: 0, bits: 0 }
    }

    #[inline]
    fn flush_bytes(&mut self) {
        while self.bits >= 8 {
            self.buf.push((self.cache & 0xFF) as u8);
            self.cache >>= 8;
            self.bits -= 8;
        }
    }

    fn write_unary(&mut self, mut ones: u32) {
        while ones >= 24 {
            self.cache |= 0x00FF_FFFFu64 << self.bits;
            self.bits += 24;
            self.flush_bytes();
            ones -= 24;
        }
        if ones > 0 {
            self.cache |= ((1u64 << ones) - 1) << self.bits;
            self.bits += ones;
        }
        // Trailing 0 terminator bit
        self.bits += 1;
        self.flush_bytes();
    }

    fn write_bits(&mut self, val: u32, n: u32) {
        if n == 0 {
            return;
        }
        let mask = if n == 32 { u32::MAX as u64 } else { (1u64 << n) - 1 };
        self.cache |= ((val as u64) & mask) << self.bits;
        self.bits += n;
        self.flush_bytes();
    }

    fn finish_with_crc(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.buf.push((self.cache & 0xFF) as u8);
            self.cache = 0;
            self.bits = 0;
        }
        let crc = tta_crc32(&self.buf);
        self.buf.extend_from_slice(&crc.to_le_bytes());
        self.buf
    }
}

fn encode_tta_packet(frames_i16: &[[i16; 2]]) -> Vec<u8> {
    let mut bw = LeBitWriter::new(frames_i16.len() * 4 + 16);
    let mut filters = [TtaFilter::new(16), TtaFilter::new(16)];
    let mut rice = [TtaRice::new(), TtaRice::new()];
    let mut last = [0i32; 2];
    let pred_shift = 5u32;

    for &[l, r] in frames_i16 {
        let (li, ri) = (i32::from(l), i32::from(r));
        // Channel decorrelation (exact inverse of `TtaDecoder::next_stereo`)
        let c0 = ri - li;
        let c1 = ri - (c0 / 2);
        let cur = [c0, c1];

        for c in 0..2 {
            let pred = ((last[c] as i64 * ((1i64 << pred_shift) - 1)) >> pred_shift) as i32;
            let filtered = cur[c].wrapping_sub(pred);
            last[c] = cur[c];

            let signed = filters[c].encode(filtered);
            let val = if signed > 0 {
                ((signed as u32) << 1) - 1
            } else {
                ((-signed) as u32) << 1
            };

            let k0 = rice[c].k0;
            let (depth, k, unary, rem) = if val < (1u32 << k0) {
                (0, k0, 0, val)
            } else {
                let shifted = val - (1u32 << k0);
                let k1 = rice[c].k1;
                (1, k1, 1 + (shifted >> k1), shifted & ((1u32 << k1) - 1))
            };

            bw.write_unary(unary);
            bw.write_bits(rem, k);

            if depth == 1 {
                rice[c].sum1 = rice[c].sum1.wrapping_add(val).wrapping_sub(rice[c].sum1 >> 4);
                if rice[c].k1 > 0 && rice[c].sum1 < (1u32 << (rice[c].k1 + 4)) {
                    rice[c].k1 -= 1;
                } else if rice[c].sum1 > (1u32 << (rice[c].k1 + 5)) {
                    rice[c].k1 += 1;
                }
            }
            rice[c].sum0 = rice[c].sum0.wrapping_add(val).wrapping_sub(rice[c].sum0 >> 4);
            if rice[c].k0 > 0 && rice[c].sum0 < (1u32 << (rice[c].k0 + 4)) {
                rice[c].k0 -= 1;
            } else if rice[c].sum0 > (1u32 << (rice[c].k0 + 5)) {
                rice[c].k0 += 1;
            }
        }
    }
    bw.finish_with_crc()
}

fn encode_tta(
    samples: &[f32],
    rate: u32,
    tags: &Tags,
    dst: &Path,
    progress: Option<&dyn Fn(f32)>,
) -> Result<(), String> {
    let stereo_i16: Vec<[i16; 2]> = samples
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[l, r]| [f32_to_i16(l), f32_to_i16(r)])
        .collect();
    let total_frames = stereo_i16.len() as u32;
    let frame_len = (((rate as u64) * 256) / 245).max(1) as usize;

    let n_pkts = stereo_i16.len().div_ceil(frame_len);
    let mut packets = Vec::with_capacity(n_pkts);
    for (pi, chunk) in stereo_i16.chunks(frame_len).enumerate() {
        packets.push(encode_tta_packet(chunk));
        if pi % 4 == 0
            && let Some(cb) = progress
        {
            cb(0.50 + (pi as f32 / n_pkts.max(1) as f32) * 0.45);
        }
    }

    let id3 = build_id3v23(tags);
    let mut out = BufWriter::new(File::create(dst).map_err(|e| e.to_string())?);
    if !id3.is_empty() {
        out.write_all(&id3).map_err(|e| e.to_string())?;
    }

    // 22-byte TTA1 header (18 bytes + 4-byte CRC32)
    let mut hdr = Vec::with_capacity(18);
    hdr.extend_from_slice(b"TTA1");
    hdr.extend_from_slice(&1u16.to_le_bytes()); // format = 1 (lossless)
    hdr.extend_from_slice(&2u16.to_le_bytes()); // channels = 2
    hdr.extend_from_slice(&16u16.to_le_bytes()); // bits = 16
    hdr.extend_from_slice(&rate.to_le_bytes());
    hdr.extend_from_slice(&total_frames.to_le_bytes());
    let hdr_crc = tta_crc32(&hdr);
    out.write_all(&hdr).map_err(|e| e.to_string())?;
    out.write_all(&hdr_crc.to_le_bytes()).map_err(|e| e.to_string())?;

    // Seek table (`u32` packet byte lengths + 4-byte CRC32)
    let mut table = Vec::with_capacity(packets.len() * 4);
    for pkt in &packets {
        table.extend_from_slice(&(pkt.len() as u32).to_le_bytes());
    }
    let table_crc = tta_crc32(&table);
    out.write_all(&table).map_err(|e| e.to_string())?;
    out.write_all(&table_crc.to_le_bytes()).map_err(|e| e.to_string())?;

    for pkt in &packets {
        out.write_all(pkt).map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())
}

#[cfg(test)]
mod output_path_tests {
    use super::*;

    #[test]
    fn a_taken_name_gets_a_number() {
        let dir = std::env::temp_dir().join("snowbeat-output-path");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fmt = EncodeFormat::Mp3 { kbps: 320 };
        assert_eq!(output_path_for(Path::new("A/01 Intro.flac"), &dir, fmt), dir.join("01 Intro.mp3"));
        std::fs::write(dir.join("01 Intro.mp3"), b"x").unwrap();
        assert_eq!(output_path_for(Path::new("B/01 Intro.flac"), &dir, fmt), dir.join("01 Intro (2).mp3"));
        // converting a file in the output folder to its own format never writes over it
        assert_eq!(output_path_for(&dir.join("01 Intro.mp3"), &dir, fmt), dir.join("01 Intro (2).mp3"));
    }
}

#[cfg(test)]
mod channel_tests {
    use super::*;

    fn tone(rate: u32, ch: usize, secs: f32) -> Vec<f32> {
        (0..(rate as f32 * secs) as usize)
            .flat_map(|n| std::iter::repeat_n((n as f32 * std::f32::consts::TAU * 700.0 / rate as f32).sin() * 0.25, ch))
            .collect()
    }

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("player-encode-{}-{name}", std::process::id()))
    }

    /// (id, body) of each ID3v2.3 frame.
    fn id3_frames(t: &[u8]) -> Vec<(String, Vec<u8>)> {
        assert_eq!(&t[..6], b"ID3\x03\x00\x00");
        let size = t[6..10].iter().fold(0usize, |a, &b| a << 7 | b as usize);
        assert_eq!(size, t.len() - 10);
        let (mut out, mut i) = (Vec::new(), 10);
        while i < t.len() {
            let n = u32::from_be_bytes(t[i + 4..i + 8].try_into().unwrap()) as usize;
            out.push((String::from_utf8_lossy(&t[i..i + 4]).into_owned(), t[i + 10..i + 10 + n].to_vec()));
            i += 10 + n;
        }
        out
    }

    /// Latin-1 whenever every character fits (not only ASCII); COMM is "eng" with an empty description, in
    /// UTF-16 with a byte-order mark on both strings when the text needs it.
    #[test]
    fn id3_latin1_and_comment_frames() {
        let t = build_id3v23(&Tags {
            title: "TG 1".into(),
            artist: "RID 7 Ünit".into(),
            comment: "TG=1; RID=7; 東京".into(),
            ..Tags::default()
        });
        let f = id3_frames(&t);
        let ids: Vec<&str> = f.iter().map(|f| f.0.as_str()).collect();
        assert_eq!(ids, ["TIT2", "TPE1", "COMM"]);
        assert_eq!(f[1].1, [&[0u8][..], b"RID 7 ", &[0xDC], b"nit"].concat());
        let c = &f[2].1;
        assert_eq!(&c[..10], b"\x01eng\xFF\xFE\x00\x00\xFF\xFE");
        let text: Vec<u16> = c[10..].chunks(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect();
        assert_eq!(String::from_utf16(&text).unwrap(), "TG=1; RID=7; 東京");
        let f = id3_frames(&build_id3v23(&Tags { comment: "TG=9021".into(), ..Tags::default() }));
        assert_eq!(f, [("COMM".to_string(), b"\x00eng\x00TG=9021".to_vec())]);
        assert!(build_id3v23(&Tags::default()).is_empty());
    }

    /// 8 kHz mono speech stays one channel at 8 kHz, at 16 kbps, with the exact length, the comment and the extra
    /// fields; decodes to about the input's level.
    #[test]
    fn opus_mono_speech_keeps_channels_rate_length_and_tags() {
        let pcm = tone(8000, 1, 1.5);
        let p = tmp("speech.opus");
        let tags = Tags {
            comment: "TG=9021; RID=5;".into(),
            extra: vec![("TG".into(), "9021".into()), ("RID".into(), "5".into())],
            ..Tags::default()
        };
        encode_pcm_channels(&pcm, 1, 8000, &tags, &p, EncodeFormat::Opus { kbps: 16 }).unwrap();
        let b = std::fs::read(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        for c in ["COMMENT=TG=9021; RID=5;", "TG=9021", "RID=5"] {
            assert!(b.windows(c.len()).any(|w| w == c.as_bytes()), "{c}");
        }
        // 16 kbps for 1.5 s is 3 KB of audio
        assert!(b.len() < 4500, "{} bytes", b.len());
        let mut r = opus_pure::OggOpusReader::new(std::io::Cursor::new(b)).unwrap();
        assert_eq!((r.head().channel_count, r.head().input_sample_rate), (1, 8000));
        let pre_skip = r.head().pre_skip as i64;
        let mut dec = opus_pure::OpusDecoder::new(8000, 1).unwrap();
        let (mut out, mut last) = (Vec::new(), 0);
        let mut buf = vec![0f32; 960];
        while let Some(pkt) = r.read_packet().unwrap() {
            let n = dec.decode(&pkt.data, 960, &mut buf).unwrap();
            out.extend_from_slice(&buf[..n]);
            last = pkt.page_granule;
        }
        assert_eq!(last - pre_skip, 72_000, "1.5 s in 48 kHz samples");
        let rms = |x: &[f32]| (x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / x.len() as f64).sqrt();
        let got = rms(&out[out.len() / 4..out.len() * 3 / 4]);
        assert!((got / (0.25 / 2f64.sqrt()) - 1.0).abs() < 0.25, "level {got:.3}");
    }

    /// Speech: 8 kHz mono stays 8 kHz at 16 kbps; 48 kHz comes down to 16 kHz (MPEG-1 has no 16 kbps), stereo at
    /// 32. Music: 44.1 kHz stereo at 192. Every audio frame at the asked bitrate; each decodes to the right length.
    #[cfg(feature = "mp3-pure")]
    #[test]
    fn pure_mp3_speech_and_music_rates() {
        for (rate, ch, kbps, out_rate) in [(8000, 1, 16, 8000), (48000, 1, 16, 16000), (16000, 2, 32, 16000), (44100, 2, 192, 44100)] {
            let p = tmp(&format!("{rate}-{ch}.mp3"));
            encode_mp3_pure(&tone(rate, ch, 4.0), ch as u16, rate, &Tags::default(), &p, kbps, None).unwrap();
            let b = std::fs::read(&p).unwrap();
            std::fs::remove_file(&p).unwrap();
            assert_ne!(&b[..3], b"ID3", "no tags, no tag");
            let k = mp3_frame_kbps(&b);
            assert!(k.len() > 10 && k[1..].iter().all(|&x| x == kbps), "{rate} Hz x{ch}: {k:?}");
            let mut d = rusty_mp3::Mp3Decoder::new();
            d.push(&b);
            d.flush();
            let (mut n, mut r, mut c) = (0, 0, 0);
            while let Ok(f) = d.next_frame() {
                (r, c) = (f.sample_rate, f.channels as usize);
                n += f.samples.len();
            }
            assert_eq!((r, c), (out_rate, ch), "{rate} Hz x{ch}");
            // all of it, plus the encoder delay and the last frame's padding (untrimmed here): under 4 frames
            let extra = (n / c) as i64 - out_rate as i64 * 4;
            assert!((0..4 * 1152).contains(&extra), "{rate} Hz x{ch}: {extra} samples over");
        }
        assert_eq!(mp3_pure_rate(8000, 320), Ok(32_000));
        assert!(mp3_pure_rate(44100, 17).is_err());
    }
}
