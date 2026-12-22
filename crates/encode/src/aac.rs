//! AAC-LC through Android's own encoder (MediaCodec): the phone's hardware encoder where it has one, else Android's.

use std::ptr;

use ndk_sys as sys;

pub struct Encoded {
    pub packets: Vec<Vec<u8>>,
    /// The AudioSpecificConfig the decoder needs (MP4's `esds`).
    pub config: Vec<u8>,
    /// Samples the encoder puts before the music.
    pub delay: u32,
}

/// The delay of Android's own encoder (c2.android.aac.encoder), which it doesn't report.
/// shortcut: assumed for any encoder that reports none, measure per encoder if a phone's own one starts songs off.
const DELAY: u32 = 2048;

struct Codec(*mut sys::AMediaCodec);

impl Drop for Codec {
    fn drop(&mut self) {
        unsafe {
            sys::AMediaCodec_stop(self.0);
            sys::AMediaCodec_delete(self.0);
        }
    }
}

fn check(s: sys::media_status_t, what: &str) -> Result<(), String> {
    if s == sys::media_status_t::AMEDIA_OK { Ok(()) } else { Err(format!("Android's AAC encoder: {what} failed ({})", s.0)) }
}

/// `pcm`: interleaved 16-bit stereo at a rate AAC has (8-48 kHz).
pub fn encode(pcm: &[i16], rate: u32, kbps: u32, progress: Option<&dyn Fn(f32)>) -> Result<Encoded, String> {
    let mut bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
    // Android's encoder drops what's still inside it at the end: silence pushes the music out (delay + a packet)
    bytes.resize(bytes.len() + (DELAY as usize + 1024) * 4, 0);
    let mut out = Encoded { packets: Vec::new(), config: Vec::new(), delay: DELAY };
    unsafe {
        let mime = c"audio/mp4a-latm".as_ptr();
        let codec = sys::AMediaCodec_createEncoderByType(mime);
        if codec.is_null() {
            return Err("this device has no AAC encoder".into());
        }
        let codec = Codec(codec);
        let fmt = sys::AMediaFormat_new();
        sys::AMediaFormat_setString(fmt, sys::AMEDIAFORMAT_KEY_MIME, mime);
        for (k, v) in [
            (sys::AMEDIAFORMAT_KEY_SAMPLE_RATE, rate as i32),
            (sys::AMEDIAFORMAT_KEY_CHANNEL_COUNT, 2),
            (sys::AMEDIAFORMAT_KEY_BIT_RATE, kbps as i32 * 1000),
            (sys::AMEDIAFORMAT_KEY_AAC_PROFILE, 2), // AAC-LC
        ] {
            sys::AMediaFormat_setInt32(fmt, k, v);
        }
        let s = sys::AMediaCodec_configure(codec.0, fmt, ptr::null_mut(), ptr::null_mut(), sys::AMEDIACODEC_CONFIGURE_FLAG_ENCODE as u32);
        sys::AMediaFormat_delete(fmt);
        check(s, "setup")?;
        check(sys::AMediaCodec_start(codec.0), "start")?;

        let (mut at, mut fed_all, mut idle) = (0usize, false, 0);
        loop {
            while !fed_all {
                let idx = sys::AMediaCodec_dequeueInputBuffer(codec.0, 0);
                if idx < 0 {
                    break;
                }
                let mut cap = 0usize;
                let buf = sys::AMediaCodec_getInputBuffer(codec.0, idx as usize, &mut cap);
                if buf.is_null() {
                    return Err("Android's AAC encoder gave no input buffer".into());
                }
                let n = (bytes.len() - at).min(cap / 4 * 4);
                ptr::copy_nonoverlapping(bytes.as_ptr().add(at), buf, n);
                let t = (at / 4) as u64 * 1_000_000 / rate as u64;
                at += n;
                fed_all = n == 0;
                let flags = if fed_all { sys::AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM as u32 } else { 0 };
                check(sys::AMediaCodec_queueInputBuffer(codec.0, idx as usize, 0, n, t, flags), "input")?;
            }
            let mut info: sys::AMediaCodecBufferInfo = std::mem::zeroed();
            let idx = sys::AMediaCodec_dequeueOutputBuffer(codec.0, &mut info, 10_000);
            if idx == sys::AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize {
                let f = sys::AMediaCodec_getOutputFormat(codec.0);
                let (mut p, mut n) = (ptr::null_mut(), 0usize);
                if sys::AMediaFormat_getBuffer(f, sys::AMEDIAFORMAT_KEY_CSD_0, &mut p, &mut n) && !p.is_null() {
                    out.config = std::slice::from_raw_parts(p.cast::<u8>(), n).to_vec();
                }
                let mut d = 0;
                if sys::AMediaFormat_getInt32(f, c"encoder-delay".as_ptr(), &mut d) && d > 0 {
                    out.delay = d as u32;
                }
                sys::AMediaFormat_delete(f);
                continue;
            }
            if idx < 0 {
                idle += 1;
                // ~5 s without a packet: stuck
                if idx != sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize && idx != sys::AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED as isize || idle > 500 {
                    return Err(format!("Android's AAC encoder stopped ({idx})"));
                }
                continue;
            }
            idle = 0;
            let mut cap = 0usize;
            let buf = sys::AMediaCodec_getOutputBuffer(codec.0, idx as usize, &mut cap);
            if !buf.is_null() && info.size > 0 {
                let b = std::slice::from_raw_parts(buf.add(info.offset as usize), info.size as usize).to_vec();
                if info.flags & sys::AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG as u32 != 0 {
                    out.config = b;
                } else {
                    out.packets.push(b);
                }
            }
            sys::AMediaCodec_releaseOutputBuffer(codec.0, idx as usize, false);
            if info.flags & sys::AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM as u32 != 0 {
                break;
            }
            if out.packets.len().is_multiple_of(64)
                && let Some(cb) = progress
            {
                cb(0.50 + at as f32 / bytes.len().max(1) as f32 * 0.42);
            }
        }
    }
    if out.packets.is_empty() || out.config.is_empty() {
        return Err("Android's AAC encoder returned nothing".into());
    }
    Ok(out)
}
