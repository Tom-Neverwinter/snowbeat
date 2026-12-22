//! The encoders live in `player-encode` (crates/encode); this adds decoding a file to transcode it.

use std::path::Path;

pub use player_encode::*;

use crate::decode::Decoder;

/// The longest song converted on a phone. shortcut: the whole song is held in memory, 1.3 GB an hour and as much again
/// while encoding, and Android would kill the app with the music; encoders that take it piece by piece lift this.
const MAX_SECS: u64 = if cfg!(target_os = "android") { 45 * 60 } else { u64::MAX / 1_000_000 };

/// Decodes `src` via [`Decoder::open`] and encodes it into `dst` in `fmt`, reporting `0.0..=1.0` progress.
/// Returns how many seconds at the end of the song could not be read (a damaged file), 0 when it is all there.
pub fn transcode_file(
    src: &Path,
    dst: &Path,
    fmt: EncodeFormat,
    progress: Option<&dyn Fn(f32)>,
) -> Result<u64, String> {
    if let Some(cb) = progress {
        cb(0.02);
    }
    let mut dec = Decoder::open(src)?;
    let rate = dec.rate;
    let total_frames = dec.frames.unwrap_or(0);
    let tags = dec.tags.clone();
    let too_long = |frames: u64| frames > MAX_SECS * rate as u64;
    let refuse = || Err(format!("{}: longer than {} minutes, too long to convert on the phone", src.display(), MAX_SECS / 60));
    if too_long(total_frames) {
        return refuse();
    }

    let mut pcm = Vec::with_capacity((total_frames as usize).min(48_000 * 600) * 2);
    let mut read_frames = 0u64;
    while let Some(chunk) = dec.next() {
        read_frames += (chunk.len() / 2) as u64;
        if too_long(read_frames) {
            return refuse();
        }
        pcm.extend_from_slice(&chunk);
        if total_frames > 0
            && let Some(cb) = progress
        {
            let frac = (read_frames as f32 / total_frames as f32).clamp(0.0, 1.0);
            cb(0.02 + frac * 0.43);
        }
    }
    if pcm.is_empty() {
        return Err(format!("{}: decoded 0 audio samples", src.display()));
    }
    encode_pcm_with_progress(&pcm, rate, &tags, dst, fmt, progress)?;
    // some lengths are estimates (MP3s without a header): a small difference says nothing
    let missing = total_frames.saturating_sub(read_frames);
    Ok(if missing > total_frames / 50 { missing / rate.max(1) as u64 } else { 0 })
}
