//! Pure-Rust decoders for formats outside Symphonia's built-in set:
//! - **Sony DSF (`.dsf`) & Philips DSDIFF (`.dff`)**: 1-bit Direct Stream Digital containers decimated 32x via
//!   a 64-tap Blackman-Harris FIR low-pass filter to 88.2 kHz (DSD64) / 176.4 kHz (DSD128) stereo float PCM.
//! - **RF64 / BWF 64-bit Wave & G.711 (A-law / u-law) / IMA-ADPCM WAV**: handles `RF64` + `ds64` (>4 GiB waves)
//!   and compressed telephony/game WAV tags (`0x0006`, `0x0007`, `0x0011`) that Symphonia's PCM reader skips.
//! - **True Audio (`TTA1`, `.tta`)**: pure-Rust lossless TTA1 frame decoder (Golomb-Rice + hybrid FIR + fixed predictor).

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::decode::Tags;
use player_encode::tta::{TtaFilter, TtaRice};

/// Unified trait for pure-Rust custom format decoders returning interleaved stereo `f32` frames.
pub trait FormatDecoder: Send {
    fn next_stereo(&mut self) -> Option<Vec<f32>>;
    /// All of the stream's `channels()`, interleaved, for surround output; decoders that only give stereo say 2.
    fn next_native(&mut self) -> Option<Vec<f32>> {
        self.next_stereo()
    }
    /// How many channels `next_native` gives.
    fn native_channels(&self) -> u16 {
        if self.channels() > 2 { self.channels() } else { 2 }
    }
    fn seek_ms(&mut self, ms: u64) -> Result<(), String>;
    /// The source's own channel count for the format line (0 = not known); the output is stereo anyway.
    fn channels(&self) -> u16 {
        0
    }
}

pub struct OpenedCustom {
    pub dec: Box<dyn FormatDecoder>,
    pub rate: u32,
    pub frames: Option<u64>,
    pub tags: Tags,
}

/// Extensions of formats that hold many songs per file; the library lists each as `file#NN` (1-based).
pub const MULTI_SONG: [&str; 3] = ["nsf", "nsfe", "gbs"];

/// How many songs a many-song file holds (None for other files).
pub fn song_count(path: &Path) -> Option<u32> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        #[cfg(feature = "nsf")]
        "nsf" | "nsfe" => crate::nsf::songs(path),
        #[cfg(feature = "gbs")]
        "gbs" => crate::gbs::songs(path),
        _ => None,
    }
}

/// The file and 1-based song of a `file#NN` path into a many-song file.
pub fn split_song(path: &Path) -> Option<(std::path::PathBuf, u32)> {
    let (file, n) = path.to_str()?.rsplit_once('#')?;
    let ext = Path::new(file).extension()?.to_str()?.to_ascii_lowercase();
    let n: u32 = n.parse().ok().filter(|&n| n > 0)?;
    MULTI_SONG.contains(&ext.as_str()).then(|| (file.into(), n))
}

/// Song `song` (0-based) of a many-song file.
fn open_song(file: &Path, song: u32) -> Result<OpenedCustom, String> {
    let _ = song;
    match file.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        #[cfg(feature = "nsf")]
        "nsf" | "nsfe" => crate::nsf::open_song(file, song),
        #[cfg(feature = "gbs")]
        "gbs" => crate::gbs::open_song(file, song),
        _ => Err(format!("{}: this build can't play its songs", file.display())),
    }
}

/// The path of song `n` (1-based) of a many-song file.
pub fn song_path(file: &Path, n: u32) -> std::path::PathBuf {
    let mut s = file.as_os_str().to_owned();
    s.push(format!("#{n:02}"));
    s.into()
}

/// Inspects magic bytes at the start of `path` (skipping leading ID3v2 if present) to dispatch custom decoders.
pub fn try_open_custom(path: &Path) -> Option<Result<OpenedCustom, String>> {
    if let Some((file, n)) = split_song(path) {
        return Some(open_song(&file, n - 1));
    }
    // a plug-in the user added plays the extensions it claims; if it can't open the file, ours still try
    if let Some(r) = crate::plugin::try_open(path) {
        return Some(r);
    }
    // MOD has no magic at the start: tracker modules go by extension
    #[cfg(feature = "tracker")]
    if path.extension().and_then(|e| e.to_str()).is_some_and(|e| crate::tracker::EXTENSIONS.contains(&e.to_ascii_lowercase().as_str())) {
        return Some(crate::tracker::open(path));
    }
    let mut f = File::open(path).ok()?;
    let mut head = [0u8; 16];
    let n = f.read(&mut head).ok()?;
    if n < 12 {
        return None;
    }

    if crate::adts::is_adts(&head) {
        return Some(crate::adts::open(path));
    }
    if &head[..4] == b"MAC " {
        return Some(crate::apewv::open_ape(path));
    }
    if &head[..4] == b"wvpk" {
        return Some(crate::apewv::open_wv(path));
    }
    if crate::wma::is_asf(&head) {
        return Some(crate::wma::open(path));
    }
    #[cfg(feature = "psf")]
    if crate::psf::is_psf1(&head) {
        return Some(crate::psf::open(path));
    }
    #[cfg(feature = "spc")]
    if crate::spc::is_spc(&head) {
        return Some(crate::spc::open(path));
    }
    #[cfg(feature = "nsf")]
    if crate::nsf::is_nsf(&head) {
        return Some(crate::nsf::open(path));
    }
    #[cfg(feature = "gbs")]
    if crate::gbs::is_gbs(&head) {
        return Some(crate::gbs::open(path));
    }
    // VGZ is gzip, so it goes by extension; plain VGM by its magic
    #[cfg(feature = "vgm")]
    if head.starts_with(b"Vgm ") || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("vgz")) {
        return Some(crate::vgm::open(path));
    }
    #[cfg(feature = "ac3")]
    if crate::ac3::is_ac3(&head) || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("ac3")) {
        return Some(crate::ac3::open(path));
    }
    #[cfg(feature = "midi")]
    if &head[..4] == b"MThd" {
        return Some(crate::midi::open(path));
    }
    if &head[..4] == b"DSD " {
        return Some(DsfDecoder::open(path));
    }
    if n >= 16 && &head[..4] == b"FRM8" && &head[12..16] == b"DSD " {
        return Some(DsdiffDecoder::open(path));
    }
    if &head[..4] == b"RF64" && &head[8..12] == b"WAVE" {
        return Some(WaveExtDecoder::open_rf64(path));
    }
    if &head[..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        match wav_tag(&mut f) {
            Some(0x0006 | 0x0007 | 0x0011) => return Some(WaveExtDecoder::open_riff(path)),
            #[cfg(feature = "ac3")]
            Some(0x2000) => return Some(crate::ac3::open(path)),
            _ => {}
        }
    }

    // TTA1 may follow an optional ID3v2 header
    let mut id3_tags = Tags::default();
    if &head[..3] == b"ID3" && n >= 10 {
        let sz = synchsafe_u32(&head[6..10]) as u64;
        let tta_off = 10 + sz;
        if let Ok(mut buf) = read_at(&mut f, 0, (10 + sz).min(512 * 1024) as usize) {
            parse_id3v2_text(&mut buf, &mut id3_tags);
        }
        let mut magic = [0u8; 4];
        if f.seek(SeekFrom::Start(tta_off)).is_ok() && f.read_exact(&mut magic).is_ok() && &magic == b"TTA1" {
            return Some(TtaDecoder::open(path, tta_off, id3_tags));
        }
        if crate::adts::is_adts(&magic) {
            return Some(crate::adts::open(path));
        }
    } else if &head[..4] == b"TTA1" {
        return Some(TtaDecoder::open(path, 0, id3_tags));
    }

    None
}

// =============================================================================
// 1. DSD -> PCM 32x Decimating Linear-Phase FIR Low-Pass Filter (DSD64 -> 88.2 kHz)
// =============================================================================

/// How many bytes (8 samples each) the filter spans. Short filters let the noise DSD has above 60 kHz through, and
/// going down to 88.2 kHz folds it into what we hear.
const DSD_SPAN: usize = 64;

/// Symmetric Blackman-Harris windowed low-pass FIR (cutoff 44 kHz at 2.8224 MHz: flat to 20 kHz, nothing left from
/// 68 kHz, where folding would reach what we hear), normalized to unity DC gain.
fn dsd_fir_taps() -> [f32; DSD_SPAN * 8] {
    let mut taps = [0.0f32; DSD_SPAN * 8];
    let fc = 44_000.0f64 / 2_822_400.0f64;
    let mid = (taps.len() - 1) as f64 / 2.0;
    let mut sum = 0.0f64;
    for (i, tap) in taps.iter_mut().enumerate() {
        let x = i as f64 - mid;
        let sinc = if x.abs() < 1e-9 {
            2.0 * std::f64::consts::PI * fc
        } else {
            (2.0 * std::f64::consts::PI * fc * x).sin() / x
        };
        let w_arg = 2.0 * std::f64::consts::PI * (i as f64) / (2.0 * mid);
        let win = 0.35875 - 0.48829 * w_arg.cos() + 0.14128 * (2.0 * w_arg).cos() - 0.01168 * (3.0 * w_arg).cos();
        let v = sinc * win;
        *tap = v as f32;
        sum += v;
    }
    for tap in &mut taps {
        *tap = (*tap as f64 / sum) as f32;
    }
    taps
}

struct DsdDecimator {
    /// For each byte of the history, what each value of it adds to the output: 8 taps in one look-up.
    table: Vec<[f32; 256]>,
    /// The last bytes per channel, oldest first.
    hist_l: [u8; DSD_SPAN],
    hist_r: [u8; DSD_SPAN],
    lsb_first: bool,
}

impl DsdDecimator {
    fn new(lsb_first: bool) -> Self {
        let silence = if lsb_first { 0x69 } else { 0x96 };
        Self {
            table: dsd_fir_taps()
                .chunks_exact(8)
                .map(|t| {
                    std::array::from_fn(|b| {
                        let bits = if lsb_first { b as u8 } else { (b as u8).reverse_bits() };
                        t.iter().enumerate().map(|(i, t)| if bits >> i & 1 != 0 { *t } else { -t }).sum()
                    })
                })
                .collect(),
            hist_l: [silence; DSD_SPAN],
            hist_r: [silence; DSD_SPAN],
            lsb_first,
        }
    }

    fn reset(&mut self) {
        let silence = if self.lsb_first { 0x69 } else { 0x96 };
        self.hist_l = [silence; DSD_SPAN];
        self.hist_r = [silence; DSD_SPAN];
    }

    /// Consumes 4 DSD bytes (32 1-bit samples) per channel and emits 1 stereo PCM frame (decimation factor 32).
    fn step_32(&mut self, l4: [u8; 4], r4: [u8; 4]) -> [f32; 2] {
        self.hist_l.copy_within(4.., 0);
        self.hist_l[DSD_SPAN - 4..].copy_from_slice(&l4);
        self.hist_r.copy_within(4.., 0);
        self.hist_r[DSD_SPAN - 4..].copy_from_slice(&r4);
        [self.convolve(&self.hist_l), self.convolve(&self.hist_r)]
    }

    fn convolve(&self, bytes: &[u8; DSD_SPAN]) -> f32 {
        let acc: f32 = bytes.iter().zip(&self.table).map(|(&b, t)| t[b as usize]).sum();
        // DSD modulation index is ~0.5 (-6 dBFS SACD reference); +3.5 dB brings loudness cleanly in line with PCM.
        (acc * 1.5).clamp(-1.0, 1.0)
    }
}

struct DsfDecoder {
    r: BufReader<File>,
    channels: usize,
    block_size: usize,
    data_start: u64,
    total_pcm_frames: u64,
    emitted_frames: u64,
    pcm_rate: u32,
    decim: DsdDecimator,
}

impl DsfDecoder {
    fn open(path: &Path) -> Result<OpenedCustom, String> {
        let err = |m: &str| format!("{}: {m}", path.display());
        let mut f = File::open(path).map_err(|e| err(&e.to_string()))?;
        let mut dsd = [0u8; 28];
        f.read_exact(&mut dsd).map_err(|_| err("truncated DSF header"))?;
        if &dsd[..4] != b"DSD " || u64::from_le_bytes(dsd[4..12].try_into().unwrap()) != 28 {
            return Err(err("invalid DSF chunk"));
        }
        let meta_ptr = u64::from_le_bytes(dsd[20..28].try_into().unwrap());

        let mut fmt = [0u8; 52];
        f.read_exact(&mut fmt).map_err(|_| err("truncated DSF fmt chunk"))?;
        if &fmt[..4] != b"fmt " {
            return Err(err("missing DSF fmt chunk"));
        }
        let fmt_size = u64::from_le_bytes(fmt[4..12].try_into().unwrap());
        if fmt_size > 52 {
            f.seek(SeekFrom::Current((fmt_size - 52) as i64)).map_err(|e| err(&e.to_string()))?;
        }
        let channels = u32::from_le_bytes(fmt[24..28].try_into().unwrap()) as usize;
        if !(1..=2).contains(&channels) {
            return Err(err("unsupported DSF channel count"));
        }
        let dsd_rate = u32::from_le_bytes(fmt[28..32].try_into().unwrap());
        if dsd_rate < 64_000 || !dsd_rate.is_multiple_of(32) {
            return Err(err("invalid DSF sample rate"));
        }
        let bits_per_sample = u32::from_le_bytes(fmt[32..36].try_into().unwrap());
        let dsd_samples = u64::from_le_bytes(fmt[36..44].try_into().unwrap());
        let block_size = u32::from_le_bytes(fmt[44..48].try_into().unwrap()) as usize;
        if block_size == 0 || !block_size.is_multiple_of(4) || block_size > 65_536 {
            return Err(err("invalid DSF block size"));
        }

        let mut data_hdr = [0u8; 12];
        f.read_exact(&mut data_hdr).map_err(|_| err("missing DSF data chunk"))?;
        if &data_hdr[..4] != b"data" {
            return Err(err("expected DSF data chunk"));
        }
        let data_start = f.stream_position().map_err(|e| err(&e.to_string()))?;

        let mut tags = Tags::default();
        if meta_ptr > data_start
            && let Ok(mut id3_buf) = read_at(&mut f, meta_ptr, 256 * 1024)
        {
            parse_id3v2_text(&mut id3_buf, &mut tags);
        }
        f.seek(SeekFrom::Start(data_start)).map_err(|e| err(&e.to_string()))?;

        let pcm_rate = dsd_rate / 32;
        let total_pcm_frames = dsd_samples / 32;
        let lsb_first = bits_per_sample == 1;

        Ok(OpenedCustom {
            dec: Box::new(DsfDecoder {
                r: BufReader::new(f),
                channels,
                block_size,
                data_start,
                total_pcm_frames,
                emitted_frames: 0,
                pcm_rate,
                decim: DsdDecimator::new(lsb_first),
            }),
            rate: pcm_rate,
            frames: Some(total_pcm_frames),
            tags,
        })
    }
}

impl FormatDecoder for DsfDecoder {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        if self.emitted_frames >= self.total_pcm_frames {
            return None;
        }
        let mut ch0 = vec![0u8; self.block_size];
        self.r.read_exact(&mut ch0).ok()?;
        let ch1 = if self.channels == 2 {
            let mut b = vec![0u8; self.block_size];
            self.r.read_exact(&mut b).ok()?;
            b
        } else {
            ch0.clone()
        };

        let frames_in_block = (self.block_size / 4) as u64;
        let keep = frames_in_block.min(self.total_pcm_frames - self.emitted_frames) as usize;
        let mut out = Vec::with_capacity(keep * 2);
        for i in 0..keep {
            let off = i * 4;
            let l4: [u8; 4] = ch0[off..off + 4].try_into().unwrap();
            let r4: [u8; 4] = ch1[off..off + 4].try_into().unwrap();
            out.extend_from_slice(&self.decim.step_32(l4, r4));
        }
        self.emitted_frames += keep as u64;
        Some(out)
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let target_frame = ((ms * self.pcm_rate as u64) / 1000).min(self.total_pcm_frames);
        let frames_per_block = (self.block_size / 4) as u64;
        let block_idx = target_frame / frames_per_block;
        let byte_off = self.data_start + block_idx * (self.block_size as u64) * (self.channels as u64);
        self.r.seek(SeekFrom::Start(byte_off)).map_err(|e| e.to_string())?;
        self.decim.reset();
        self.emitted_frames = block_idx * frames_per_block;
        Ok(())
    }
}

struct DsdiffDecoder {
    r: BufReader<File>,
    channels: usize,
    data_start: u64,
    total_pcm_frames: u64,
    emitted_frames: u64,
    pcm_rate: u32,
    decim: DsdDecimator,
}

impl DsdiffDecoder {
    fn open(path: &Path) -> Result<OpenedCustom, String> {
        let err = |m: &str| format!("{}: {m}", path.display());
        let mut f = File::open(path).map_err(|e| err(&e.to_string()))?;
        let mut hdr = [0u8; 16];
        f.read_exact(&mut hdr).map_err(|_| err("truncated DSDIFF header"))?;
        if &hdr[..4] != b"FRM8" || &hdr[12..16] != b"DSD " {
            return Err(err("not a DSDIFF file"));
        }

        let mut dsd_rate = 2_822_400u32;
        let mut channels = 2usize;
        let mut data_start = 0u64;
        let mut data_bytes = 0u64;
        let mut tags = Tags::default();

        loop {
            let mut ch_hdr = [0u8; 12];
            if f.read_exact(&mut ch_hdr).is_err() {
                break;
            }
            let id = &ch_hdr[..4];
            let sz = u64::from_be_bytes(ch_hdr[4..12].try_into().unwrap());
            let pos = f.stream_position().unwrap_or(0);

            if id == b"PROP" && sz >= 4 {
                let mut prop_type = [0u8; 4];
                let _ = f.read_exact(&mut prop_type);
                let end = pos.saturating_add(sz);
                while f.stream_position().unwrap_or(end) + 12 <= end {
                    let mut sub = [0u8; 12];
                    if f.read_exact(&mut sub).is_err() {
                        break;
                    }
                    let sid = &sub[..4];
                    let ssz = u64::from_be_bytes(sub[4..12].try_into().unwrap());
                    let spos = f.stream_position().unwrap_or(end);
                    if sid == b"FS  " && ssz >= 4 {
                        let mut b = [0u8; 4];
                        if f.read_exact(&mut b).is_ok() {
                            dsd_rate = u32::from_be_bytes(b);
                        }
                    } else if sid == b"CHNL" && ssz >= 2 {
                        let mut b = [0u8; 2];
                        if f.read_exact(&mut b).is_ok() {
                            channels = u16::from_be_bytes(b) as usize;
                        }
                    } else if sid == b"CMPR" && ssz >= 4 {
                        let mut cmpr = [0u8; 4];
                        if f.read_exact(&mut cmpr).is_ok() && &cmpr != b"DSD " {
                            return Err(err("DST-compressed DSDIFF is not supported yet"));
                        }
                    }
                    // a huge size would wrap back onto this sub-chunk and read it forever
                    let snext = spos.saturating_add(ssz).saturating_add(ssz & 1);
                    if snext <= spos || f.seek(SeekFrom::Start(snext)).is_err() {
                        break;
                    }
                }
            } else if id == b"DSD " {
                data_start = pos;
                data_bytes = sz;
            } else if id == b"ID3 "
                && let Ok(mut buf) = read_at(&mut f, pos, sz.min(256 * 1024) as usize)
            {
                parse_id3v2_text(&mut buf, &mut tags);
            }

            let next = pos.saturating_add(sz).saturating_add(sz & 1);
            if next <= pos || f.seek(SeekFrom::Start(next)).is_err() {
                break;
            }
        }

        if data_start == 0 || !(1..=2).contains(&channels) || dsd_rate < 64_000 {
            return Err(err("missing valid DSDIFF audio chunk"));
        }
        f.seek(SeekFrom::Start(data_start)).map_err(|e| err(&e.to_string()))?;
        let pcm_rate = dsd_rate / 32;
        let total_pcm_frames = data_bytes / (4 * channels as u64);

        Ok(OpenedCustom {
            dec: Box::new(DsdiffDecoder {
                r: BufReader::new(f),
                channels,
                data_start,
                total_pcm_frames,
                emitted_frames: 0,
                pcm_rate,
                decim: DsdDecimator::new(false),
            }),
            rate: pcm_rate,
            frames: Some(total_pcm_frames),
            tags,
        })
    }
}

impl FormatDecoder for DsdiffDecoder {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        if self.emitted_frames >= self.total_pcm_frames {
            return None;
        }
        let batch = 1024u64.min(self.total_pcm_frames - self.emitted_frames) as usize;
        let mut raw = vec![0u8; batch * 4 * self.channels];
        self.r.read_exact(&mut raw).ok()?;
        let mut out = Vec::with_capacity(batch * 2);
        if self.channels == 2 {
            for i in 0..batch {
                let b = &raw[i * 8..i * 8 + 8];
                let l4 = [b[0], b[2], b[4], b[6]];
                let r4 = [b[1], b[3], b[5], b[7]];
                out.extend_from_slice(&self.decim.step_32(l4, r4));
            }
        } else {
            for i in 0..batch {
                let l4: [u8; 4] = raw[i * 4..i * 4 + 4].try_into().unwrap();
                out.extend_from_slice(&self.decim.step_32(l4, l4));
            }
        }
        self.emitted_frames += batch as u64;
        Some(out)
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let target = ((ms * self.pcm_rate as u64) / 1000).min(self.total_pcm_frames);
        let byte_off = self.data_start + target * 4 * (self.channels as u64);
        self.r.seek(SeekFrom::Start(byte_off)).map_err(|e| e.to_string())?;
        self.decim.reset();
        self.emitted_frames = target;
        Ok(())
    }
}

// =============================================================================
// 2. RF64 / BWF 64-bit Wave & G.711 (A-law / u-law) / IMA-ADPCM WAV Decoder
// =============================================================================

/// The format tag in a RIFF WAVE's `fmt ` chunk.
fn wav_tag(f: &mut File) -> Option<u16> {
    f.seek(SeekFrom::Start(12)).ok()?;
    loop {
        let mut ch = [0u8; 8];
        f.read_exact(&mut ch).ok()?;
        let sz = u32::from_le_bytes(ch[4..8].try_into().unwrap()) as u64;
        if &ch[..4] == b"fmt " && sz >= 16 {
            let mut fmt = [0u8; 16];
            f.read_exact(&mut fmt).ok()?;
            return Some(u16::from_le_bytes([fmt[0], fmt[1]]));
        }
        f.seek(SeekFrom::Current((sz + (sz & 1)) as i64)).ok()?;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaveCodec {
    PcmInt(u16),
    PcmFloat(u16),
    ALaw,
    MuLaw,
    ImaAdpcm(usize),
}

struct WaveExtDecoder {
    r: BufReader<File>,
    codec: WaveCodec,
    channels: usize,
    rate: u32,
    data_start: u64,
    data_end: u64,
    pos: u64,
}

impl WaveExtDecoder {
    fn open_rf64(path: &Path) -> Result<OpenedCustom, String> {
        Self::open_inner(path, true)
    }

    fn open_riff(path: &Path) -> Result<OpenedCustom, String> {
        Self::open_inner(path, false)
    }

    fn open_inner(path: &Path, is_rf64: bool) -> Result<OpenedCustom, String> {
        let err = |m: &str| format!("{}: {m}", path.display());
        let mut f = File::open(path).map_err(|e| err(&e.to_string()))?;
        let file_len = f.metadata().map_err(|e| err(&e.to_string()))?.len();
        f.seek(SeekFrom::Start(12)).map_err(|e| err(&e.to_string()))?;

        let mut ds64_data_size: Option<u64> = None;
        let mut codec: Option<WaveCodec> = None;
        let mut channels = 0usize;
        let mut rate = 0u32;
        let mut data_start = 0u64;
        let mut data_size = 0u64;
        let mut tags = Tags::default();

        while let Ok(pos) = f.stream_position() {
            if pos + 8 > file_len {
                break;
            }
            let mut ch = [0u8; 8];
            if f.read_exact(&mut ch).is_err() {
                break;
            }
            let id = &ch[..4];
            let sz32 = u32::from_le_bytes(ch[4..8].try_into().unwrap());
            let mut sz = sz32 as u64;
            if is_rf64 && id == b"data" && sz32 == 0xFFFF_FFFF {
                sz = ds64_data_size.unwrap_or_else(|| file_len.saturating_sub(pos + 8));
            }
            let body_pos = pos + 8;

            if id == b"ds64" && sz >= 24 {
                let mut ds = [0u8; 24];
                if f.read_exact(&mut ds).is_ok() {
                    ds64_data_size = Some(u64::from_le_bytes(ds[8..16].try_into().unwrap()));
                }
            } else if id == b"fmt " && sz >= 16 {
                let mut fmt = vec![0u8; sz.min(64) as usize];
                f.read_exact(&mut fmt).map_err(|_| err("truncated fmt chunk"))?;
                let mut tag = u16::from_le_bytes([fmt[0], fmt[1]]);
                channels = u16::from_le_bytes([fmt[2], fmt[3]]) as usize;
                rate = u32::from_le_bytes(fmt[4..8].try_into().unwrap());
                let block_align = u16::from_le_bytes([fmt[12], fmt[13]]) as usize;
                let bits = u16::from_le_bytes([fmt[14], fmt[15]]);
                if tag == 0xFFFE && fmt.len() >= 40 {
                    tag = u16::from_le_bytes([fmt[24], fmt[25]]);
                }
                codec = match tag {
                    0x0001 => Some(WaveCodec::PcmInt(bits)),
                    0x0003 => Some(WaveCodec::PcmFloat(bits)),
                    0x0006 => Some(WaveCodec::ALaw),
                    0x0007 => Some(WaveCodec::MuLaw),
                    0x0011 => Some(WaveCodec::ImaAdpcm(block_align.max(32))),
                    _ => None,
                };
            } else if id == b"LIST" && sz >= 4 {
                if let Ok(buf) = read_at(&mut f, body_pos, sz.min(128 * 1024) as usize) {
                    parse_riff_info(&buf, &mut tags);
                }
            } else if (id == b"id3 " || id == b"ID3 ")
                && let Ok(mut buf) = read_at(&mut f, body_pos, sz.min(256 * 1024) as usize)
            {
                parse_id3v2_text(&mut buf, &mut tags);
            } else if id == b"data" {
                data_start = body_pos;
                data_size = if sz32 == 0xFFFF_FFFF && !is_rf64 {
                    file_len.saturating_sub(body_pos)
                } else {
                    sz.min(file_len.saturating_sub(body_pos))
                };
            }

            let next = body_pos.saturating_add(sz).saturating_add(sz & 1);
            if next <= body_pos || f.seek(SeekFrom::Start(next)).is_err() {
                break;
            }
        }

        let Some(codec) = codec else {
            return Err(err("unsupported WAV format tag"));
        };
        if channels == 0 || channels > 8 || rate == 0 || data_start == 0 {
            return Err(err("invalid WAV parameters"));
        }

        let frames = match codec {
            WaveCodec::PcmInt(b) | WaveCodec::PcmFloat(b) => {
                let bps = (b as u64 / 8).max(1) * channels as u64;
                Some(data_size / bps)
            }
            WaveCodec::ALaw | WaveCodec::MuLaw => Some(data_size / channels as u64),
            WaveCodec::ImaAdpcm(ba) => {
                let blocks = data_size / ba as u64;
                let spb = ((ba.saturating_sub(4 * channels)) * 2 / channels + 1) as u64;
                Some(blocks * spb)
            }
        };

        f.seek(SeekFrom::Start(data_start)).map_err(|e| err(&e.to_string()))?;
        Ok(OpenedCustom {
            dec: Box::new(WaveExtDecoder {
                r: BufReader::new(f),
                codec,
                channels,
                rate,
                data_start,
                data_end: data_start + data_size,
                pos: data_start,
            }),
            rate,
            frames,
            tags,
        })
    }
}

impl FormatDecoder for WaveExtDecoder {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        if self.pos >= self.data_end {
            return None;
        }
        let rem = (self.data_end - self.pos) as usize;
        match self.codec {
            WaveCodec::ImaAdpcm(ba) => {
                if rem < ba {
                    return None;
                }
                let mut blk = vec![0u8; ba];
                self.r.read_exact(&mut blk).ok()?;
                self.pos += ba as u64;
                Some(decode_ima_block(&blk, self.channels))
            }
            _ => {
                let bpf = match self.codec {
                    WaveCodec::PcmInt(b) | WaveCodec::PcmFloat(b) => (b as usize / 8).max(1) * self.channels,
                    WaveCodec::ALaw | WaveCodec::MuLaw => self.channels,
                    WaveCodec::ImaAdpcm(_) => unreachable!(),
                };
                let n_frames = (rem / bpf).min(2048);
                if n_frames == 0 {
                    return None;
                }
                let mut raw = vec![0u8; n_frames * bpf];
                self.r.read_exact(&mut raw).ok()?;
                self.pos += raw.len() as u64;

                let mut ch_buf = Vec::with_capacity(n_frames * self.channels);
                match self.codec {
                    WaveCodec::PcmInt(8) => {
                        for &b in &raw {
                            ch_buf.push((b as f32 - 128.0) / 128.0);
                        }
                    }
                    WaveCodec::PcmInt(16) => {
                        for c in raw.as_chunks::<2>().0 {
                            ch_buf.push(i16::from_le_bytes(*c) as f32 / 32768.0);
                        }
                    }
                    WaveCodec::PcmInt(24) => {
                        for c in raw.as_chunks::<3>().0 {
                            let v = ((c[2] as i32) << 24 | (c[1] as i32) << 16 | (c[0] as i32) << 8) >> 8;
                            ch_buf.push(v as f32 / 8_388_608.0);
                        }
                    }
                    WaveCodec::PcmInt(32) => {
                        for c in raw.as_chunks::<4>().0 {
                            ch_buf.push(i32::from_le_bytes(*c) as f32 / 2_147_483_648.0);
                        }
                    }
                    WaveCodec::PcmFloat(32) => {
                        for c in raw.as_chunks::<4>().0 {
                            ch_buf.push(f32::from_le_bytes(*c));
                        }
                    }
                    WaveCodec::PcmFloat(64) => {
                        for c in raw.as_chunks::<8>().0 {
                            ch_buf.push(f64::from_le_bytes(*c) as f32);
                        }
                    }
                    WaveCodec::ALaw => {
                        for &b in &raw {
                            ch_buf.push(alaw_to_f32(b));
                        }
                    }
                    WaveCodec::MuLaw => {
                        for &b in &raw {
                            ch_buf.push(ulaw_to_f32(b));
                        }
                    }
                    _ => return None,
                }
                Some(crate::decode::downmix_to_stereo(&ch_buf, self.channels))
            }
        }
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let target_frame = (ms * self.rate as u64) / 1000;
        let byte_off = match self.codec {
            WaveCodec::ImaAdpcm(ba) => {
                let spb = ((ba.saturating_sub(4 * self.channels)) * 2 / self.channels + 1).max(1) as u64;
                (target_frame / spb) * ba as u64
            }
            WaveCodec::PcmInt(b) | WaveCodec::PcmFloat(b) => target_frame * (b as u64 / 8).max(1) * self.channels as u64,
            WaveCodec::ALaw | WaveCodec::MuLaw => target_frame * self.channels as u64,
        };
        let new_pos = (self.data_start + byte_off).min(self.data_end);
        self.r.seek(SeekFrom::Start(new_pos)).map_err(|e| e.to_string())?;
        self.pos = new_pos;
        Ok(())
    }
}

fn ulaw_to_f32(u: u8) -> f32 {
    let u = !u;
    let sign = u & 0x80;
    let exp = ((u >> 4) & 0x07) as i32;
    let mant = (u & 0x0F) as i32;
    let mut s = ((mant << 3) + 0x84) << exp;
    s -= 0x84;
    if sign != 0 { -s as f32 / 32768.0 } else { s as f32 / 32768.0 }
}

fn alaw_to_f32(a: u8) -> f32 {
    let a = a ^ 0x55;
    let sign = a & 0x80;
    let exp = ((a >> 4) & 0x07) as i32;
    let mant = (a & 0x0F) as i32;
    let s = if exp == 0 {
        (mant << 4) + 8
    } else {
        ((mant << 4) + 0x108) << (exp - 1)
    };
    if sign == 0 { -s as f32 / 32768.0 } else { s as f32 / 32768.0 }
}

const IMA_INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];
const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107,
    118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963,
    1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894,
    6484, 7132, 7845, 8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794,
    32767,
];

fn ima_step(nibble: u8, pred: &mut i32, idx: &mut i32) -> f32 {
    let step = IMA_STEP_TABLE[*idx as usize];
    let mut diff = step >> 3;
    if (nibble & 1) != 0 {
        diff += step >> 2;
    }
    if (nibble & 2) != 0 {
        diff += step >> 1;
    }
    if (nibble & 4) != 0 {
        diff += step;
    }
    if (nibble & 8) != 0 {
        *pred = (*pred - diff).clamp(-32768, 32767);
    } else {
        *pred = (*pred + diff).clamp(-32768, 32767);
    }
    *idx = (*idx + IMA_INDEX_TABLE[(nibble & 0x0F) as usize]).clamp(0, 88);
    *pred as f32 / 32768.0
}

fn decode_ima_block(blk: &[u8], ch: usize) -> Vec<f32> {
    if blk.len() < 4 * ch || !(1..=2).contains(&ch) {
        return Vec::new();
    }
    let mut pred = [0i32; 2];
    let mut idx = [0i32; 2];
    let mut out = Vec::new();
    for c in 0..ch {
        pred[c] = i16::from_le_bytes([blk[c * 4], blk[c * 4 + 1]]) as i32;
        idx[c] = (blk[c * 4 + 2] as i32).clamp(0, 88);
    }
    if ch == 1 {
        let s = pred[0] as f32 / 32768.0;
        out.extend_from_slice(&[s, s]);
        for &b in &blk[4..] {
            let s0 = ima_step(b & 0x0F, &mut pred[0], &mut idx[0]);
            out.extend_from_slice(&[s0, s0]);
            let s1 = ima_step(b >> 4, &mut pred[0], &mut idx[0]);
            out.extend_from_slice(&[s1, s1]);
        }
    } else {
        out.extend_from_slice(&[pred[0] as f32 / 32768.0, pred[1] as f32 / 32768.0]);
        for word_pair in blk[8..].as_chunks::<8>().0 {
            let mut l_s = [0.0f32; 8];
            let mut r_s = [0.0f32; 8];
            for i in 0..4 {
                l_s[i * 2] = ima_step(word_pair[i] & 0x0F, &mut pred[0], &mut idx[0]);
                l_s[i * 2 + 1] = ima_step(word_pair[i] >> 4, &mut pred[0], &mut idx[0]);
                r_s[i * 2] = ima_step(word_pair[4 + i] & 0x0F, &mut pred[1], &mut idx[1]);
                r_s[i * 2 + 1] = ima_step(word_pair[4 + i] >> 4, &mut pred[1], &mut idx[1]);
            }
            for i in 0..8 {
                out.extend_from_slice(&[l_s[i], r_s[i]]);
            }
        }
    }
    out
}

// =============================================================================
// 3. Pure-Rust True Audio (`TTA1`, `.tta`) Lossless Decoder
// =============================================================================

struct TtaDecoder {
    r: BufReader<File>,
    channels: usize,
    bits: u16,
    rate: u32,
    total_frames: u64,
    default_frame_len: usize,
    frame_offsets: Vec<(u64, u32)>,
    cur_frame: usize,
    /// Samples to drop from the next frame: a seek lands inside it.
    skip: usize,
}

struct LeBitReader<'a> {
    data: &'a [u8],
    pos: usize,
    cache: u64,
    bits: u32,
}

impl<'a> LeBitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, cache: 0, bits: 0 }
    }

    fn refill(&mut self) {
        while self.bits <= 56 && self.pos < self.data.len() {
            self.cache |= (self.data[self.pos] as u64) << self.bits;
            self.pos += 1;
            self.bits += 8;
        }
    }

    fn read_unary(&mut self) -> Option<u32> {
        let mut unary = 0u32;
        loop {
            self.refill();
            if self.bits == 0 {
                return None;
            }
            if (self.cache & 1) == 0 {
                self.cache >>= 1;
                self.bits -= 1;
                return Some(unary);
            }
            self.cache >>= 1;
            self.bits -= 1;
            unary += 1;
            if unary > 65_536 {
                return None;
            }
        }
    }

    fn read_bits(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        self.refill();
        if self.bits < n {
            return None;
        }
        let mask = if n == 32 { u32::MAX as u64 } else { (1u64 << n) - 1 };
        let v = (self.cache & mask) as u32;
        self.cache >>= n;
        self.bits -= n;
        Some(v)
    }
}

impl TtaDecoder {
    fn open(path: &Path, start_off: u64, tags: Tags) -> Result<OpenedCustom, String> {
        let err = |m: &str| format!("{}: {m}", path.display());
        let mut f = File::open(path).map_err(|e| err(&e.to_string()))?;
        f.seek(SeekFrom::Start(start_off)).map_err(|e| err(&e.to_string()))?;
        let mut hdr = [0u8; 22];
        f.read_exact(&mut hdr).map_err(|_| err("truncated TTA1 header"))?;
        if &hdr[..4] != b"TTA1" {
            return Err(err("invalid TTA1 magic"));
        }
        let format = u16::from_le_bytes([hdr[4], hdr[5]]);
        if format != 1 {
            return Err(err("unsupported TTA format (encrypted TTA is not supported)"));
        }
        let channels = u16::from_le_bytes([hdr[6], hdr[7]]) as usize;
        let bits = u16::from_le_bytes([hdr[8], hdr[9]]);
        let rate = u32::from_le_bytes(hdr[10..14].try_into().unwrap());
        let total_frames = u32::from_le_bytes(hdr[14..18].try_into().unwrap()) as u64;
        // the packet buffer is sized from the rate: a garbage rate would ask for gigabytes
        if !(1..=8).contains(&channels) || !matches!(bits, 8 | 16 | 24) || !(1..=768_000).contains(&rate) || total_frames == 0 {
            return Err(err("invalid TTA1 stream parameters"));
        }

        let default_frame_len = ((rate as u64 * 256) / 245) as usize;
        let n_packets = total_frames.div_ceil(default_frame_len as u64) as usize;
        if n_packets > 2_000_000 {
            return Err(err("unreasonable TTA seek table"));
        }
        let mut table_raw = vec![0u8; n_packets * 4 + 4];
        f.read_exact(&mut table_raw).map_err(|_| err("truncated TTA seek table"))?;

        let mut cur_off = f.stream_position().map_err(|e| err(&e.to_string()))?;
        let mut frame_offsets = Vec::with_capacity(n_packets);
        for c in table_raw[..n_packets * 4].as_chunks::<4>().0 {
            let sz = u32::from_le_bytes(*c);
            frame_offsets.push((cur_off, sz));
            cur_off += sz as u64;
        }

        Ok(OpenedCustom {
            dec: Box::new(TtaDecoder {
                r: BufReader::new(f),
                channels,
                bits,
                rate,
                total_frames,
                default_frame_len,
                frame_offsets,
                cur_frame: 0,
                skip: 0,
            }),
            rate,
            frames: Some(total_frames),
            tags,
        })
    }
}

impl FormatDecoder for TtaDecoder {
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        let &(off, sz) = self.frame_offsets.get(self.cur_frame)?;
        let is_last = self.cur_frame + 1 == self.frame_offsets.len();
        let samples_in_pkt = if is_last {
            let rem = (self.total_frames as usize) % self.default_frame_len;
            if rem == 0 { self.default_frame_len } else { rem }
        } else {
            self.default_frame_len
        };
        self.cur_frame += 1;
        // a packet is never much bigger than its raw samples; a garbage seek entry would ask for gigabytes
        if sz < 4 || sz as usize > self.default_frame_len * self.channels * 4 + 1024 {
            return None;
        }
        self.r.seek(SeekFrom::Start(off)).ok()?;
        let mut pkt = vec![0u8; sz as usize];
        self.r.read_exact(&mut pkt).ok()?;
        let mut out = self.decode_packet(&pkt, samples_in_pkt).unwrap_or_else(|| {
            crate::log("a damaged TTA packet plays as silence");
            vec![0.0; samples_in_pkt * 2]
        });
        out.drain(..(std::mem::take(&mut self.skip) * 2).min(out.len()));
        Some(out)
    }

    fn seek_ms(&mut self, ms: u64) -> Result<(), String> {
        let target_sample = ((ms * self.rate as u64) / 1000).min(self.total_frames);
        self.skip = target_sample as usize % self.default_frame_len;
        self.cur_frame = ((target_sample as usize) / self.default_frame_len).min(self.frame_offsets.len());
        Ok(())
    }
}

impl TtaDecoder {
    /// One packet as stereo; None when it's damaged.
    fn decode_packet(&self, pkt: &[u8], samples_in_pkt: usize) -> Option<Vec<f32>> {

        let mut br = LeBitReader::new(&pkt[..pkt.len() - 4]);
        let mut filters = vec![TtaFilter::new(self.bits); self.channels];
        let mut rice = vec![TtaRice::new(); self.channels];
        let mut last = vec![0i32; self.channels];
        let pred_shift = match self.bits {
            8 => 4,
            16 => 5,
            _ => 5,
        };

        let mut raw_i32 = vec![0i32; samples_in_pkt * self.channels];
        for frame_i in 0..samples_in_pkt {
            for c in 0..self.channels {
                let unary = br.read_unary()?;
                let (depth, k) = if unary == 0 {
                    (0, rice[c].k0)
                } else {
                    (1, rice[c].k1)
                };
                let val = if depth == 1 {
                    ((unary - 1) << k) + br.read_bits(k)? + (1 << rice[c].k0)
                } else {
                    br.read_bits(k)?
                };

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

                let signed = if (val & 1) != 0 {
                    ((val + 1) >> 1) as i32
                } else {
                    -((val >> 1) as i32)
                };
                let filtered = filters[c].decode(signed);
                let pred = ((last[c] as i64 * ((1i64 << pred_shift) - 1)) >> pred_shift) as i32;
                let cur = filtered.wrapping_add(pred);
                last[c] = cur;
                raw_i32[frame_i * self.channels + c] = cur;
            }
            // Undo channel decorrelation at end of frame
            if self.channels > 1 {
                let base = frame_i * self.channels;
                let last_c = self.channels - 1;
                raw_i32[base + last_c] = raw_i32[base + last_c].wrapping_add(raw_i32[base + last_c - 1] / 2);
                for c in (0..last_c).rev() {
                    raw_i32[base + c] = raw_i32[base + c + 1].wrapping_sub(raw_i32[base + c]);
                }
            }
        }

        let scale = match self.bits {
            8 => 1.0 / 128.0f32,
            16 => 1.0 / 32_768.0f32,
            _ => 1.0 / 8_388_608.0f32,
        };
        let floats: Vec<f32> = raw_i32.into_iter().map(|s| (s as f32 * scale).clamp(-1.0, 1.0)).collect();
        Some(crate::decode::downmix_to_stereo(&floats, self.channels))
    }
}

// =============================================================================
// Shared ID3v2 / RIFF INFO metadata readers for custom containers
// =============================================================================

pub fn synchsafe_u32(b: &[u8]) -> u32 {
    ((b[0] as u32 & 0x7F) << 21) | ((b[1] as u32 & 0x7F) << 14) | ((b[2] as u32 & 0x7F) << 7) | (b[3] as u32 & 0x7F)
}

pub(crate) fn read_at(f: &mut File, offset: u64, max_len: usize) -> Result<Vec<u8>, std::io::Error> {
    let saved = f.stream_position()?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    f.by_ref().take(max_len as u64).read_to_end(&mut buf)?;
    let _ = f.seek(SeekFrom::Start(saved));
    Ok(buf)
}

fn parse_riff_info(buf: &[u8], tags: &mut Tags) {
    if buf.len() < 4 || &buf[..4] != b"INFO" {
        return;
    }
    let mut pos = 4usize;
    while pos + 8 <= buf.len() {
        let id = &buf[pos..pos + 4];
        let sz = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + sz > buf.len() {
            break;
        }
        let val = String::from_utf8_lossy(&buf[pos..pos + sz]).trim_matches('\0').trim().to_string();
        match id {
            b"INAM" if tags.title.is_empty() => tags.title = val,
            b"IART" if tags.artist.is_empty() => tags.artist = val,
            b"IPRD" if tags.album.is_empty() => tags.album = val,
            b"IGNR" if tags.genre.is_empty() => tags.genre = val,
            b"ICRD" if tags.year == 0 => tags.year = val.chars().take(4).collect::<String>().parse().unwrap_or(0),
            b"ITRK" if tags.track == 0 => tags.track = val.parse().unwrap_or(0),
            _ => {}
        }
        pos += sz + (sz & 1);
    }
}

pub(crate) fn parse_id3v2_text(buf: &mut [u8], tags: &mut Tags) {
    if buf.len() < 10 || &buf[..3] != b"ID3" {
        return;
    }
    let ver = buf[3];
    let tag_len = (synchsafe_u32(&buf[6..10]) as usize).min(buf.len() - 10);
    let mut pos = 10usize;
    let end = 10 + tag_len;
    while pos + 10 <= end {
        let fid = &buf[pos..pos + 4];
        if fid[0] == 0 {
            break;
        }
        let fsz = if ver == 4 {
            synchsafe_u32(&buf[pos + 4..pos + 8]) as usize
        } else {
            u32::from_be_bytes(buf[pos + 4..pos + 8].try_into().unwrap()) as usize
        };
        pos += 10;
        if fsz == 0 || pos + fsz > end {
            break;
        }
        let body = &buf[pos..pos + fsz];
        if fid[0] == b'T' && fid != b"TXXX" {
            let text = decode_id3_string(body);
            match fid {
                b"TIT2" if tags.title.is_empty() => tags.title = text,
                b"TPE1" if tags.artist.is_empty() => tags.artist = text,
                b"TALB" if tags.album.is_empty() => tags.album = text,
                b"TPE2" if tags.album_artist.is_empty() => tags.album_artist = text,
                b"TCON" if tags.genre.is_empty() => tags.genre = text,
                b"TCOM" if tags.composer.is_empty() => tags.composer = text,
                b"TYER" | b"TDRC" if tags.year == 0 => {
                    tags.year = text.chars().take(4).collect::<String>().parse().unwrap_or(0);
                }
                b"TRCK" if tags.track == 0 => {
                    tags.track = text.split('/').next().unwrap_or("").parse().unwrap_or(0);
                }
                _ => {}
            }
        }
        pos += fsz;
    }
}

fn decode_id3_string(body: &[u8]) -> String {
    if body.is_empty() {
        return String::new();
    }
    let s = match body[0] {
        0 => body[1..].iter().map(|&b| b as char).collect::<String>(),
        1 if body.len() >= 3 => {
            let le = body[1] == 0xFF && body[2] == 0xFE;
            let units: Vec<u16> = body[3..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| if le { u16::from_le_bytes(c) } else { u16::from_be_bytes(c) })
                .collect();
            String::from_utf16_lossy(&units)
        }
        2 => {
            let units: Vec<u16> = body[1..].as_chunks::<2>().0.iter().map(|&c| u16::from_be_bytes(c)).collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::from_utf8_lossy(&body[1..]).into_owned(),
    };
    s.trim_matches('\0').trim().to_string()
}
