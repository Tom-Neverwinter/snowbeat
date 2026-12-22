//! AAC-LC packets for the M4A writer: the phone's own encoder on Android, a pure-Rust one everywhere else.

pub struct Encoded {
    pub packets: Vec<Vec<u8>>,
    /// The AudioSpecificConfig the decoder needs (MP4's `esds`).
    pub config: Vec<u8>,
    /// Samples the encoder puts before the music.
    pub delay: u32,
}

/// `pcm`: interleaved stereo at a rate AAC has (8-48 kHz).
pub fn encode(pcm: &[f32], rate: u32, kbps: u32, progress: Option<&dyn Fn(f32)>) -> Result<Encoded, String> {
    // Android's is slower but keeps drum hits cleaner (measured on a Pixel, 2026-12), so Rust is the fallback there
    #[cfg(target_os = "android")]
    if let Ok(e) = crate::aac_android::encode(&pcm.iter().map(|&s| crate::f32_to_i16(s)).collect::<Vec<_>>(), rate, kbps, progress) {
        return Ok(e);
    }
    rust(pcm, rate, kbps, progress)
}

fn rust(pcm: &[f32], rate: u32, kbps: u32, progress: Option<&dyn Fn(f32)>) -> Result<Encoded, String> {
    use chelys_aac::{Config, Encoder, Framing, Rate};
    // a packet of 1024 samples holds at most 6144 bits per channel, less a byte of framing: a cap at low sample rates
    let bits_per_second = (kbps * 1000).min(rate * (6144 * 2 - 8) / 1024);
    let mut enc = Encoder::new(Config::new(rate, 2, Rate::Constant { bits_per_second }).framing(Framing::Raw)).map_err(|e| e.to_string())?;
    let (config, delay) = (enc.audio_specific_config(), enc.delay() as u32);
    let mut packets = Vec::new();
    let mut sink = |p: &[u8]| packets.push(p.to_vec());
    crate::feed(pcm, progress, |block| enc.encode_interleaved(block, &mut sink).map_err(|e| e.to_string()))?;
    enc.finish(&mut sink);
    Ok(Encoded { packets, config, delay })
}
