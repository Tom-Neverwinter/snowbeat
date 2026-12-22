//! Android's own decoders (MediaExtractor + MediaCodec) for files our decoders can't open: on a Pixel that's
//! AC-3/E-AC-3 (Dolby's decoder) and whatever else the phone ships. Registered with
//! `player_decode::decode::Decoder::set_fallback` at start-up.

use std::ffi::{CStr, CString};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr;

use ndk_sys as sys;
use player_decode::codecs::{FormatDecoder, OpenedCustom};

struct Mc {
    /// Hand out every channel (surround output) instead of stereo.
    native: bool,
    ex: *mut sys::AMediaExtractor,
    codec: *mut sys::AMediaCodec,
    channels: usize,
    /// Output is 32-bit float (asked for), else 16-bit.
    float: bool,
    input_done: bool,
    output_done: bool,
    _file: std::fs::File,
}

// the handles are only used from the decoder's own thread at a time
unsafe impl Send for Mc {}

impl Drop for Mc {
    fn drop(&mut self) {
        unsafe {
            sys::AMediaCodec_stop(self.codec);
            sys::AMediaCodec_delete(self.codec);
            sys::AMediaExtractor_delete(self.ex);
        }
    }
}

fn int(fmt: *mut sys::AMediaFormat, key: *const std::os::raw::c_char) -> Option<i32> {
    let mut v = 0;
    unsafe { sys::AMediaFormat_getInt32(fmt, key, &mut v) }.then_some(v)
}

pub fn open(path: &Path) -> Result<OpenedCustom, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let len = file.metadata().map_err(|e| e.to_string())?.len() as i64;
    unsafe {
        let ex = sys::AMediaExtractor_new();
        if sys::AMediaExtractor_setDataSourceFd(ex, file.as_raw_fd(), 0, len) != sys::media_status_t::AMEDIA_OK {
            sys::AMediaExtractor_delete(ex);
            return Err("Android can't read this file either".into());
        }
        for i in 0..sys::AMediaExtractor_getTrackCount(ex) {
            let fmt = sys::AMediaExtractor_getTrackFormat(ex, i);
            let mut mime: *const std::os::raw::c_char = ptr::null();
            let audio = sys::AMediaFormat_getString(fmt, sys::AMEDIAFORMAT_KEY_MIME, &mut mime) && CStr::from_ptr(mime).to_bytes().starts_with(b"audio/");
            if !audio {
                sys::AMediaFormat_delete(fmt);
                continue;
            }
            let mime_s = CStr::from_ptr(mime).to_string_lossy().into_owned();
            let codec = sys::AMediaCodec_createDecoderByType(CString::new(mime_s.clone()).unwrap().as_ptr());
            if codec.is_null() {
                player_decode::log(&format!("platform decoder: none for {mime_s}"));
                sys::AMediaFormat_delete(fmt);
                continue;
            }
            // ENCODING_PCM_FLOAT; a decoder that won't gives 16-bit, read from the output format
            sys::AMediaFormat_setInt32(fmt, sys::AMEDIAFORMAT_KEY_PCM_ENCODING, 4);
            let rate = int(fmt, sys::AMEDIAFORMAT_KEY_SAMPLE_RATE).unwrap_or(0);
            let channels = int(fmt, sys::AMEDIAFORMAT_KEY_CHANNEL_COUNT).unwrap_or(2).max(1) as usize;
            let mut dur_us = 0i64;
            let has_dur = sys::AMediaFormat_getInt64(fmt, sys::AMEDIAFORMAT_KEY_DURATION, &mut dur_us);
            let ok = sys::AMediaCodec_configure(codec, fmt, ptr::null_mut(), ptr::null_mut(), 0) == sys::media_status_t::AMEDIA_OK
                && sys::AMediaCodec_start(codec) == sys::media_status_t::AMEDIA_OK;
            sys::AMediaFormat_delete(fmt);
            if !ok || rate <= 0 {
                player_decode::log(&format!("platform decoder: {mime_s} refused (rate {rate})"));
                sys::AMediaCodec_delete(codec);
                continue;
            }
            sys::AMediaExtractor_selectTrack(ex, i);
            player_decode::log(&format!("platform decoder: {mime_s} {rate} Hz {channels} ch"));
            let tags = player_decode::decode::Tags { title: path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(), ..Default::default() };
            let dec = Mc { native: false, ex, codec, channels, float: true, input_done: false, output_done: false, _file: file };
            return Ok(OpenedCustom {
                dec: Box::new(dec),
                rate: rate as u32,
                frames: has_dur.then(|| (dur_us.max(0) as u64) * rate as u64 / 1_000_000),
                tags,
            });
        }
        sys::AMediaExtractor_delete(ex);
    }
    Err("no audio track Android can decode".into())
}

impl Mc {
    fn feed(&mut self) {
        unsafe {
            while !self.input_done {
                let idx = sys::AMediaCodec_dequeueInputBuffer(self.codec, 0);
                if idx < 0 {
                    return;
                }
                let mut cap = 0usize;
                let buf = sys::AMediaCodec_getInputBuffer(self.codec, idx as usize, &mut cap);
                let n = sys::AMediaExtractor_readSampleData(self.ex, buf, cap);
                if n < 0 {
                    sys::AMediaCodec_queueInputBuffer(self.codec, idx as usize, 0, 0, 0, sys::AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM);
                    self.input_done = true;
                    return;
                }
                let t = sys::AMediaExtractor_getSampleTime(self.ex).max(0) as u64;
                sys::AMediaCodec_queueInputBuffer(self.codec, idx as usize, 0, n as usize, t, 0);
                sys::AMediaExtractor_advance(self.ex);
            }
        }
    }
}

impl FormatDecoder for Mc {
    fn channels(&self) -> u16 {
        self.channels as u16
    }

    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        // a stuck decoder shouldn't hang the engine: ~2 s of 10 ms waits
        for _ in 0..200 {
            if self.output_done {
                return None;
            }
            self.feed();
            unsafe {
                let mut info: sys::AMediaCodecBufferInfo = std::mem::zeroed();
                let idx = sys::AMediaCodec_dequeueOutputBuffer(self.codec, &mut info, 10_000);
                if idx == sys::AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize {
                    let f = sys::AMediaCodec_getOutputFormat(self.codec);
                    self.channels = int(f, sys::AMEDIAFORMAT_KEY_CHANNEL_COUNT).unwrap_or(self.channels as i32).max(1) as usize;
                    self.float = int(f, sys::AMEDIAFORMAT_KEY_PCM_ENCODING).unwrap_or(2) == 4;
                    sys::AMediaFormat_delete(f);
                    continue;
                }
                if idx < 0 {
                    continue;
                }
                let mut cap = 0usize;
                let buf = sys::AMediaCodec_getOutputBuffer(self.codec, idx as usize, &mut cap);
                let bytes = std::slice::from_raw_parts(buf.add(info.offset as usize), (info.size.max(0) as usize).min(cap));
                let pcm: Vec<f32> = if self.float {
                    bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()
                } else {
                    bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b) as f32 / 32768.0).collect()
                };
                sys::AMediaCodec_releaseOutputBuffer(self.codec, idx as usize, false);
                if info.flags & sys::AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM != 0 {
                    self.output_done = true;
                }
                if !pcm.is_empty() {
                    return Some(if self.native { pcm } else { player_decode::decode::downmix_to_stereo(&pcm, self.channels) });
                }
            }
        }
        None
    }

    fn next_native(&mut self) -> Option<Vec<f32>> {
        self.native = true;
        self.next_stereo()
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        unsafe {
            sys::AMediaExtractor_seekTo(self.ex, ms as i64 * 1000, sys::SeekMode::AMEDIAEXTRACTOR_SEEK_PREVIOUS_SYNC);
            sys::AMediaCodec_flush(self.codec);
        }
        (self.input_done, self.output_done) = (false, false);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    fn start_binder() {
        // a bare program has no binder threads for the codec service's replies (an app has them from Java)
        unsafe extern "C" {
            fn dlopen(name: *const std::os::raw::c_char, flags: i32) -> *mut std::ffi::c_void;
            fn dlsym(h: *mut std::ffi::c_void, name: *const std::os::raw::c_char) -> *mut std::ffi::c_void;
        }
        unsafe {
            let f = dlsym(dlopen(c"libbinder_ndk.so".as_ptr(), 2), c"ABinderProcess_startThreadPool".as_ptr());
            assert!(!f.is_null());
            std::mem::transmute::<*mut std::ffi::c_void, extern "C" fn()>(f)();
        }
    }

    /// On the phone (adb): an E-AC-3 5.1 file (made with ffmpeg, pushed to /data/local/tmp) plays through the
    /// fallback, at its length, with a seek.
    #[test]
    #[ignore]
    fn eac3_through_android() {
        crate::engine::Engine::new();
        start_binder();
        player_decode::set_log(|m| eprintln!("{m}"));
        for f in ["t51.eac3", "t51.mka", "t51.mp4"] {
            println!("{f}: {:?}", super::open(std::path::Path::new(&format!("/data/local/tmp/{f}"))).map(|o| o.rate));
        }
        let p = std::path::Path::new("/data/local/tmp/t51.mp4");
        let mut d = crate::decode::Decoder::open(p).expect("open");
        let (mut n, mut sq) = (0usize, 0f64);
        while let Some(b) = d.next() {
            n += b.len() / 2;
            sq += b.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
        }
        let rms = (sq / (2 * n).max(1) as f64).sqrt();
        println!("rate {} frames {:?} decoded {n} ({:.2} s) rms {rms:.3}", d.rate, d.frames, n as f64 / d.rate as f64);
        assert!((n as f64 / d.rate as f64 - 5.0).abs() < 0.2 && rms > 0.05);
        d.seek(3000).unwrap();
        let m: usize = std::iter::from_fn(|| d.next()).map(|b| b.len() / 2).sum();
        println!("after seek to 3 s: {:.2} s left", m as f64 / d.rate as f64);
        assert!((m as f64 / d.rate as f64 - 2.0).abs() < 0.2);
    }

    /// On the phone (adb): AAC from Android's encoder comes back through our decoder at the same length, lined up
    /// with the original to the sample, and tagged.
    #[test]
    #[ignore]
    fn aac_through_android_and_back() {
        use player_encode::{EncodeFormat, Tags, encode_pcm};
        start_binder();
        let dst = std::path::Path::new("/data/local/tmp/aac-test.m4a");
        for (rate, out_rate) in [(44_100u32, 44_100u32), (48_000, 48_000), (96_000, 48_000)] {
            // a rising sweep: only one lag lines it up
            let n = rate as usize * 5 + 333;
            let pcm: Vec<f32> = (0..n)
                .flat_map(|i| {
                    let t = i as f64 / rate as f64;
                    let v = (std::f64::consts::TAU * (200.0 * t + 300.0 * t * t)).sin() as f32 * 0.4;
                    [v, v * 0.5]
                })
                .collect();
            let tags = Tags { title: "Sweep".into(), artist: "Ann".into(), ..Default::default() };
            encode_pcm(&pcm, rate, &tags, dst, EncodeFormat::M4aAac { kbps: 256 }).unwrap();
            let mut d = crate::decode::Decoder::open(dst).unwrap();
            assert_eq!((d.rate, d.tags.title.as_str(), d.tags.artist.as_str()), (out_rate, "Sweep", "Ann"));
            let lead = d.tags.gapless_lead;
            let got: Vec<f32> = std::iter::from_fn(|| d.next()).flatten().collect();
            let want = player_encode::resample_stereo(&pcm, rate, out_rate);
            let at = out_rate as usize; // compare a second, from 1 s in
            let err = |lag: i64| (0..at).map(|i| (got[((at + i) as i64 + lag) as usize * 2] - want[(at + i) * 2]).powi(2) as f64).sum::<f64>();
            let best = (-4000..=4000).min_by(|a, b| err(*a).total_cmp(&err(*b))).unwrap();
            let rms = (err(best) / at as f64).sqrt();
            println!("{rate}: lead {lead}, {} of {} frames, lag {best}, error rms {rms:.5}, {} bytes", got.len() / 2, want.len() / 2, std::fs::metadata(dst).unwrap().len());
            assert_eq!((got.len(), best), (want.len(), 0));
            assert!(rms < 0.01);
        }
    }
}
