//! One file decoded to interleaved stereo `f32`:
//! - **Symphonia** for MP3 (with LAME gapless), FLAC (with MD5 verify), Ogg Vorbis, AAC, ISO-MP4/M4A/M4B
//!   (AAC-LC & ALAC, plus `iTunSMPB` gapless lead/tail trimming), PCM/float WAV, AIFF, and PCM/ALAC CAF.
//! - **`opus-pure`** for Ogg Opus (`.opus` & Opus-in-`.ogg`, mono/stereo + 5.1/7.1 multistream) and Apple CAF Opus (`.caf`).
//! - **`crate::codecs`** pure-Rust decoders for Sony DSF (`.dsf`), Philips DSDIFF (`.dff`), 64-bit RF64/BWF (`.rf64`, `.bwf`),
//!   G.711 A-law / µ-law / IMA-ADPCM `.wav`, and True Audio lossless (`TTA1`, `.tta`).

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use base64::Engine as _;
use opus_pure::{CafOpusReader, MAX_PACKET_SAMPLES, OggOpusReader, OpusDecoder, OpusMSDecoder, Trim};
use crate::joined::ToRate;
use symphonia::core::audio::{AudioBufferRef, SampleBuffer, Signal};
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTagKey};
use symphonia::core::probe::{Hint, ProbeResult};
use symphonia::core::units::{Time, TimeBase};

pub use player_encode::Tags;

/// Filling tags while decoding (the struct itself lives in player-encode).
pub(crate) trait TagRead {
    fn put(&mut self, key: &str, v: &str);
    fn add_symphonia(&mut self, r: &MetadataRevision);
}

/// A rating tag's value in stars (0 = unrated): FMPS 0.0–1.0, 1–5 stars, 0–10, or 0–100 (MusicBee, MP4 "rate").
fn stars(v: &str) -> u8 {
    let Ok(x) = v.trim().parse::<f32>() else { return 0 };
    let five = if v.contains('.') && x <= 1.0 {
        x * 5.0
    } else if x <= 5.0 {
        x
    } else if x <= 10.0 {
        x / 2.0
    } else {
        x / 20.0
    };
    five.round().clamp(0.0, 5.0) as u8
}

#[test]
fn rating_scales_map_to_stars() {
    assert_eq!([stars("0.8"), stars("4"), stars("8"), stars("80"), stars("100"), stars("0"), stars("x")], [4, 4, 4, 4, 5, 0, 0]);
}

impl TagRead for Tags {
    /// One tag by its lower-case Vorbis comment name (other formats' tags are mapped onto these). First one wins.
    fn put(&mut self, key: &str, v: &str) {
        let v = v.trim();
        let num = || v.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0);
        // "-6.54 dB", "0.988"
        let db = || v.trim_end_matches(|c: char| c.is_alphabetic() || c == ' ').parse::<f32>().ok();
        // Opus R128 gains: Q7.8 dB relative to -23 LUFS; ReplayGain's reference level is 5 dB louder
        let r128 = || v.parse::<i32>().ok().map(|q| q as f32 / 256.0 + 5.0);
        let s = |f: &mut String| {
            if f.is_empty() {
                *f = v.to_string();
            }
        };
        let o = |f: &mut Option<f32>, x: Option<f32>| {
            if f.is_none() {
                *f = x;
            }
        };
        match key {
            "title" => s(&mut self.title),
            "artist" => s(&mut self.artist),
            "album" => s(&mut self.album),
            "albumartist" | "album artist" | "album_artist" => s(&mut self.album_artist),
            "genre" => s(&mut self.genre),
            "composer" => s(&mut self.composer),
            "lyrics" | "unsyncedlyrics" | "uslt" | "©lyr" => s(&mut self.lyrics),
            "rating" | "fmps_rating" | "rate" if self.rating == 0 => self.rating = stars(v),
            "date" | "year" if self.year == 0 => self.year = num(),
            "tracknumber" | "track" if self.track == 0 => self.track = num(),
            "discnumber" | "disc" if self.disc == 0 => self.disc = num(),
            "replaygain_track_gain" => o(&mut self.rg_track, db()),
            "replaygain_album_gain" => o(&mut self.rg_album, db()),
            "replaygain_track_peak" => o(&mut self.rg_track_peak, db()),
            "replaygain_album_peak" => o(&mut self.rg_album_peak, db()),
            "r128_track_gain" => o(&mut self.rg_track, r128()),
            "r128_album_gain" => o(&mut self.rg_album, r128()),
            "itunsmpb" if self.gapless_valid.is_none() => {
                if let Some((lead, valid)) = parse_itunsmpb(v) {
                    self.gapless_lead = lead;
                    self.gapless_valid = Some(valid);
                }
            }
            _ => {}
        }
    }

    fn add_symphonia(&mut self, r: &MetadataRevision) {
        for tag in r.tags() {
            if tag.key.starts_with("POPM") {
                // Windows Media Player's POPM byte steps: 1, 64, 128, 196, 255
                if let Ok(b) = tag.value.to_string().trim().parse::<u32>()
                    && b > 0
                    && self.rating == 0
                {
                    self.rating = match b {
                        1..=31 => 1,
                        32..=95 => 2,
                        96..=159 => 3,
                        160..=223 => 4,
                        _ => 5,
                    };
                }
                continue;
            }
            let key = match tag.std_key {
                Some(StandardTagKey::TrackTitle) => "title",
                Some(StandardTagKey::Artist) => "artist",
                Some(StandardTagKey::Album) => "album",
                Some(StandardTagKey::AlbumArtist) => "albumartist",
                Some(StandardTagKey::Genre) => "genre",
                Some(StandardTagKey::Composer) => "composer",
                Some(StandardTagKey::Lyrics) => "lyrics",
                Some(StandardTagKey::Rating) => "rating",
                Some(StandardTagKey::Date) => "date",
                Some(StandardTagKey::TrackNumber) => "tracknumber",
                Some(StandardTagKey::DiscNumber) => "discnumber",
                Some(StandardTagKey::ReplayGainTrackGain) => "replaygain_track_gain",
                Some(StandardTagKey::ReplayGainAlbumGain) => "replaygain_album_gain",
                Some(StandardTagKey::ReplayGainTrackPeak) => "replaygain_track_peak",
                Some(StandardTagKey::ReplayGainAlbumPeak) => "replaygain_album_peak",
                _ => {
                    // ID3 "TXXX:REPLAYGAIN_TRACK_GAIN", MP4 "----:com.apple.iTunes:iTunSMPB"
                    let k = tag.key.rsplit(':').next().unwrap_or("").to_ascii_lowercase();
                    self.put(&k, &tag.value.to_string());
                    continue;
                }
            };
            self.put(key, &tag.value.to_string());
        }
    }
}

/// Parses Apple `iTunSMPB` hex fields: `00000000 <lead_delay> <end_pad> <valid_samples_64>`.
fn parse_itunsmpb(v: &str) -> Option<(u32, u64)> {
    let mut parts = v.split_whitespace();
    let _zero = u32::from_str_radix(parts.next()?, 16).ok()?;
    let lead = u32::from_str_radix(parts.next()?, 16).ok()?;
    let _pad = u32::from_str_radix(parts.next()?, 16).ok()?;
    let valid = u64::from_str_radix(parts.next()?, 16).ok()?;
    (valid > 0).then_some((lead, valid))
}

/// Which of a block's `frames` are part of the song: not the encoder's lead-in (`skip` more frames) nor what comes after
/// its end (`left` frames away, when known). None: all lead-in, on to the next block. Empty: the song is over.
fn kept(skip: &mut usize, left: &mut Option<u64>, frames: usize) -> Option<std::ops::Range<usize>> {
    let drop = (*skip).min(frames);
    *skip -= drop;
    if drop == frames {
        return None;
    }
    let mut keep = frames - drop;
    if let Some(left) = left {
        keep = (keep as u64).min(*left) as usize;
        *left -= keep as u64;
    }
    Some(drop..drop + keep)
}

fn interleave(l: &[f32], r: &[f32]) -> Vec<f32> {
    let mut v = vec![0.0; l.len() * 2];
    for ((f, l), r) in v.as_chunks_mut::<2>().0.iter_mut().zip(l).zip(r) {
        *f = [*l, *r];
    }
    v
}

/// ITU-R BS.775 surround-to-stereo downmix (mono duplicated, stereo unchanged, 3..=8+ channels unity-sum normalized so peaks <= 1.0).
pub fn downmix_to_stereo(samples: &[f32], ch: usize) -> Vec<f32> {
    const C: f32 = std::f32::consts::FRAC_1_SQRT_2;
    match ch {
        0 => Vec::new(),
        1 => interleave(samples, samples),
        2 => samples.to_vec(),
        3 => {
            // 1 / (1 + 1/sqrt(2)) = 0.5857864
            const K3: f32 = 0.585_786_4;
            samples
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|f| {
                    let c = f[2] * C;
                    [(f[0] + c) * K3, (f[1] + c) * K3]
                })
                .collect()
        }
        4 => {
            const K4: f32 = 0.585_786_4;
            samples
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|f| [(f[0] + f[2] * C) * K4, (f[1] + f[3] * C) * K4])
                .collect()
        }
        5 => {
            // 1 / (1 + 2/sqrt(2)) = 0.41421357
            const K5: f32 = 0.414_213_57;
            samples
                .as_chunks::<5>()
                .0
                .iter()
                .flat_map(|f| {
                    let c = f[2] * C;
                    [(f[0] + c + f[3] * C) * K5, (f[1] + c + f[4] * C) * K5]
                })
                .collect()
        }
        6 => {
            // Standard 5.1 (FL, FR, FC, LFE at -10 dB, SL, SR): 1 / (1 + 2/sqrt(2) + 0.3162) = 0.3662
            const K6: f32 = 0.366_2;
            samples
                .as_chunks::<6>()
                .0
                .iter()
                .flat_map(|f| {
                    let mid = f[2] * C + f[3] * 0.316_2;
                    [(f[0] + mid + f[4] * C) * K6, (f[1] + mid + f[5] * C) * K6]
                })
                .collect()
        }
        // 6.1 (FL, FR, FC, LFE, BC, SL, SR): the back centre to both sides
        7 => samples
            .as_chunks::<7>()
            .0
            .iter()
            .flat_map(|f| {
                let mid = f[2] * C + f[3] * 0.316_2 + f[4] * 0.5;
                [(f[0] + mid + f[5] * C) * 0.309, (f[1] + mid + f[6] * C) * 0.309]
            })
            .collect(),
        _ => samples
            .chunks_exact(ch)
            .flat_map(|f| {
                let mut l = f[0] + f[2] * C + f[3] * 0.316_2;
                let mut r = f[1] + f[2] * C + f[3] * 0.316_2;
                for (idx, &s) in f[4..].iter().enumerate() {
                    if idx % 2 == 0 {
                        l += s * C;
                    } else {
                        r += s * C;
                    }
                }
                [(l * 0.31).clamp(-1.0, 1.0), (r * 0.31).clamp(-1.0, 1.0)]
            })
            .collect(),
    }
}

enum OpusCodec {
    MonoStereo(Box<OpusDecoder>),
    /// With where each channel in WAV order sits in the stream's (empty: as it comes).
    Surround(OpusMSDecoder, &'static [usize]),
}

/// Opus surround comes in Vorbis order (L C R, sides, backs, LFE last): where WAV's channels are in it.
fn vorbis_to_wav(ch: usize) -> &'static [usize] {
    match ch {
        3 => &[0, 2, 1],
        5 => &[0, 2, 1, 3, 4],
        6 => &[0, 2, 1, 5, 3, 4],
        7 => &[0, 2, 1, 6, 5, 3, 4],
        8 => &[0, 2, 1, 7, 5, 6, 3, 4],
        _ => &[],
    }
}

impl OpusCodec {
    fn decode(&mut self, pkt: &[u8], block: &mut [f32]) -> Result<usize, opus_pure::Error> {
        match self {
            Self::MonoStereo(d) => d.decode(pkt, MAX_PACKET_SAMPLES, block),
            Self::Surround(d, order) => {
                let n = d.decode(pkt, MAX_PACKET_SAMPLES, block)?;
                let ch = order.len();
                for f in block[..n * ch].chunks_exact_mut(ch.max(1)) {
                    let was: [f32; 8] = std::array::from_fn(|i| f.get(i).copied().unwrap_or(0.0));
                    f.iter_mut().zip(*order).for_each(|(x, &i)| *x = was[i]);
                }
                Ok(n)
            }
        }
    }

    fn reset(&mut self) -> Result<(), opus_pure::Error> {
        match self {
            Self::MonoStereo(d) => d.reset_state(),
            Self::Surround(d, _) => d.reset_state(),
        }
    }
}

struct OpusState {
    r: OggOpusReader<BufReader<File>>,
    dec: OpusCodec,
    trim: Trim,
    ch: usize,
    block: Vec<f32>,
}

struct CafOpusState {
    r: CafOpusReader<BufReader<File>>,
    dec: OpusDecoder,
    trim: Trim,
    ch: usize,
    block: Vec<f32>,
}

enum Inner {
    Sym {
        fmt: Box<dyn FormatReader>,
        dec: Box<dyn symphonia::core::codecs::Decoder>,
        track: u32,
        tb: Option<TimeBase>,
        buf: Option<SampleBuffer<f32>>,
        gapless_lead: usize,
    },
    Opus(Box<OpusState>),
    CafOpus(Box<CafOpusState>),
    Custom(Box<dyn crate::codecs::FormatDecoder>),
    /// AAC demuxed by Symphonia, decoded by aac-decoder (which also does HE-AAC: SBR and PS).
    Aac(Box<AacState>),
}

struct AacState {
    fmt: Box<dyn FormatReader>,
    dec: aac_decoder::Decoder,
    track: u32,
    tb: Option<TimeBase>,
    gapless_lead: usize,
    /// How to make a fresh decoder (after a seek): the AudioSpecificConfig, else rate and channels.
    config: (Option<Box<[u8]>>, u32, u8),
    /// The last block's rate: a stream can turn HE-AAC, twice the rate, partway.
    rate: u32,
    /// The last block, interleaved (the first one is decoded while opening, to learn the rate).
    block: Vec<f32>,
    ch: usize,
    first: bool,
}

fn aac_decoder_for(config: &(Option<Box<[u8]>>, u32, u8)) -> Result<aac_decoder::Decoder, String> {
    match config.0.as_deref().map(aac_decoder::AudioSpecificConfig::parse) {
        Some(Ok(asc)) => Ok(aac_decoder::Decoder::new(&asc)),
        _ => aac_decoder::Decoder::from_raw(config.1, config.2).map_err(|e| format!("{e:?}")),
    }
}

pub struct Decoder {
    inner: Inner,
    pub rate: u32,
    /// The file's own channel count (it plays as stereo; more are mixed down); 0 = not known.
    pub channels: u16,
    /// Hand out all `channels` (surround output) instead of mixing down to stereo; only for more than two.
    pub native: bool,
    /// Length in frames, when the container says (gapless-trimmed for MP3 LAME, M4A `iTunSMPB`, and Ogg/CAF Opus).
    pub frames: Option<u64>,
    pub tags: Tags,
    /// Frames still to drop after a seek (or initial `iTunSMPB` encoder delay).
    skip: usize,
    /// For the parts of a joined file that aren't at `rate`.
    conv: ToRate,
    /// Remaining valid frames before `iTunSMPB` end-padding begins (`None` when not capped by `iTunSMPB`).
    remaining_valid: Option<u64>,
    /// The library's notes on this song's volume, looked up from [`GAIN_NOTES`] when it opens.
    pub gain_note: GainNote,
    /// A CUE track: where it starts in the real file (ms) and its length in frames (`None` = to the end).
    cue: Option<(u64, Option<u64>)>,
    /// Frames of the CUE track still to play.
    cue_left: Option<u64>,
}

/// Code pages for old tags saved as "Latin-1" that are really another script: the setting's name and label.
pub const TAG_CHARSETS: [(&str, &str); 9] = [
    ("", "Automatic (as tagged)"),
    ("windows-1251", "Cyrillic"),
    ("windows-1250", "Central European"),
    ("windows-1253", "Greek"),
    ("windows-1254", "Turkish"),
    ("shift_jis", "Japanese"),
    ("gbk", "Chinese (Simplified)"),
    ("big5", "Chinese (Traditional)"),
    ("euc-kr", "Korean"),
];

/// The chosen [`TAG_CHARSETS`] name ("" = none).
pub static TAG_CHARSET: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Old ID3/RIFF text is often a local code page stored as Latin-1, which reads as "Ãåíåðàë". With a code page
/// chosen, such text is read again in it. FLAC, Ogg and MP4 tags are UTF-8 by their specs and are left alone.
fn recode_tags(path: &Path, t: &mut Tags) {
    let cs = TAG_CHARSET.lock().unwrap().clone();
    let Some(enc) = encoding_rs::Encoding::for_label(cs.as_bytes()) else { return };
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if !matches!(ext.as_str(), "mp3" | "mp2" | "wav" | "aif" | "aiff" | "ape" | "wv" | "mpc" | "tta") {
        return;
    }
    for f in [&mut t.title, &mut t.artist, &mut t.album, &mut t.album_artist, &mut t.genre, &mut t.composer] {
        *f = recode(f, enc);
    }
}

fn recode(s: &str, enc: &'static encoding_rs::Encoding) -> String {
    // only text that is all Latin-1 with some high characters can be a misread code page
    if !s.chars().all(|c| (c as u32) < 256) || s.is_ascii() {
        return s.to_string();
    }
    let bytes: Vec<u8> = s.chars().map(|c| c as u8).collect();
    let (out, _, bad) = enc.decode(&bytes);
    if bad { s.to_string() } else { out.into_owned() }
}

#[test]
fn latin1_misread_text_is_read_again_in_the_chosen_code_page() {
    let cyr = encoding_rs::WINDOWS_1251;
    let (bytes, _, _) = cyr.encode("Привет");
    let misread: String = bytes.iter().map(|&b| b as char).collect();
    assert_eq!(recode(&misread, cyr), "Привет");
    assert_eq!(recode("Hello", cyr), "Hello");
    assert_eq!(recode("Ünïcødé ✓", cyr), "Ünïcødé ✓", "real Unicode is left alone");
    let (sj, _, _) = encoding_rs::SHIFT_JIS.encode("日本");
    assert_eq!(recode(&sj.iter().map(|&b| b as char).collect::<String>(), encoding_rs::SHIFT_JIS), "日本");
}

/// Per-song volume the library knows and the tags don't: the user's offset and a measured loudness gain.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GainNote {
    /// The user's "volume for this song", in dB (0 = as is).
    pub user_db: f32,
    /// ReplayGain-style gain from the app's own loudness scan, for files without ReplayGain tags.
    pub scanned_db: Option<f32>,
    /// The user's "speed for this song" (0 = the player's speed).
    pub speed: f32,
}

/// The song's loudness shape for a waveform seekbar: the peak of each of `buckets` equal slices, 0..1.
/// Decodes the whole file, so call it off the UI thread.
pub fn waveform(path: &Path, buckets: usize) -> Option<Vec<f32>> {
    if is_url(path) {
        return None; // a stream has no end to measure
    }
    let mut d = Decoder::open(path).ok()?;
    let mut peaks = Vec::new(); // one per 1/20 s, bucketed at the end (the length isn't always known up front)
    let step = (d.rate as usize / 20).max(1) * 2;
    let (mut cur, mut n) = (0.0f32, 0usize);
    while let Some(block) = d.next() {
        for &x in &block {
            cur = cur.max(x.abs());
            n += 1;
            if n == step {
                peaks.push(cur);
                (cur, n) = (0.0, 0);
            }
        }
    }
    if n > 0 {
        peaks.push(cur);
    }
    if peaks.is_empty() || buckets == 0 {
        return None;
    }
    Some(
        (0..buckets)
            .map(|b| {
                let (lo, hi) = (b * peaks.len() / buckets, ((b + 1) * peaks.len() / buckets).max(b * peaks.len() / buckets + 1));
                peaks[lo.min(peaks.len() - 1)..hi.min(peaks.len())].iter().fold(0.0f32, |a, &x| a.max(x)).min(1.0)
            })
            .collect(),
    )
}

/// Gain notes by path, filled by the app from its library (decoding has no database).
pub static GAIN_NOTES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, GainNote>>> =
    std::sync::LazyLock::new(Default::default);

/// Ogg and CAF Opus always decode at 48 kHz, whatever rate they were made from (RFC 7845).
const OPUS_RATE: i32 = 48_000;

fn is_opus(path: &Path) -> bool {
    let mut head = [0u8; 64];
    File::open(path)
        .and_then(|mut f| f.read(&mut head))
        .is_ok_and(|n| head[..n].starts_with(b"OggS") && head[..n].windows(8).any(|w| w == b"OpusHead"))
}

fn is_caf(path: &Path) -> bool {
    let mut head = [0u8; 8];
    File::open(path)
        .and_then(|mut f| f.read(&mut head))
        .is_ok_and(|n| n >= 4 && &head[..4] == b"caff")
}

/// Scans the tail of an Ogg Opus file (up to 64 KiB) for the last `OggS` page header and extracts its 64-bit granule position.
fn probe_ogg_opus_final_granule(path: &Path) -> Option<u64> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let read_len = len.min(65_536) as usize;
    f.seek(SeekFrom::Start(len - read_len as u64)).ok()?;
    let mut tail = vec![0u8; read_len];
    f.read_exact(&mut tail).ok()?;

    // Walk backwards to find the last valid `OggS` v0 header with a non-negative granulepos.
    for i in (0..tail.len().saturating_sub(27)).rev() {
        if &tail[i..i + 4] == b"OggS" && tail[i + 4] == 0 {
            let gp = i64::from_le_bytes(tail[i + 6..i + 14].try_into().unwrap());
            if gp > 0 {
                return Some(gp as u64);
            }
        }
    }
    None
}

/// An internet stream (http:// or https://) rather than a file.
pub fn is_url(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.starts_with("http://") || s.starts_with("https://")
}

/// A stream's bytes, read off the network by their own thread so a stalled connection can't hang the player:
/// a read waits at most 15 s, then fails.
#[cfg(feature = "net")]
struct NetReader {
    rx: std::sync::Mutex<std::sync::mpsc::Receiver<Vec<u8>>>,
    buf: Vec<u8>,
    pos: usize,
}

#[cfg(feature = "net")]
impl NetReader {
    fn new(mut body: impl Read + Send + 'static) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);
        let _ = std::thread::Builder::new().name("stream".into()).spawn(move || {
            let mut chunk = vec![0u8; 16 * 1024];
            // ends at the stream's end or error, or once the decoder is gone (send fails)
            while let Ok(n @ 1..) = body.read(&mut chunk) {
                if tx.send(chunk[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        NetReader { rx: std::sync::Mutex::new(rx), buf: Vec::new(), pos: 0 }
    }
}

#[cfg(feature = "net")]
impl Read for NetReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.buf.len() {
            match self.rx.get_mut().unwrap().recv_timeout(std::time::Duration::from_secs(15)) {
                Ok(b) => (self.buf, self.pos) = (b, 0),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(0),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return Err(std::io::ErrorKind::TimedOut.into()),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// The part of a file from `base` on, `len` bytes long.
struct Part {
    f: File,
    base: u64,
    len: u64,
}

impl Read for Part {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        self.f.read(out)
    }
}

impl Seek for Part {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let to = match to {
            SeekFrom::Start(n) => SeekFrom::Start(n.saturating_add(self.base)),
            rel => rel,
        };
        self.f.seek(to).map(|n| n.saturating_sub(self.base))
    }
}

impl symphonia::core::io::MediaSource for Part {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

/// On the way to a seek's target (`skip` samples ahead), a packet is counted without decoding it: decoding two hours of
/// a mix takes many seconds. The last 80 ms before the target are decoded, which is what Opus needs to settle.
fn skip_opus(skip: &mut usize, pkt: &opus_pure::ogg::OggPacket, trim: &mut Trim, ch: usize) -> bool {
    const SETTLE: usize = OPUS_RATE as usize * 80 / 1000;
    if *skip < SETTLE + MAX_PACKET_SAMPLES {
        return false;
    }
    let Ok(n) = opus_pure::packet::samples(&pkt.data, OPUS_RATE) else { return false };
    *skip -= trim.keep_range(pkt, n * ch).len() / ch;
    true
}

/// Where the MP4 is in a file that starts with an ID3 tag (an M4A renamed to .mp3 and tagged as one), as start and
/// length; for any other file, all of it.
fn mp4_after_id3(f: &mut File) -> std::io::Result<(u64, u64)> {
    let mut h = [0u8; 10];
    let (mut base, mut end) = (0, f.metadata()?.len());
    if f.read_exact(&mut h).is_ok() && h.starts_with(b"ID3") {
        let at = 10 + crate::codecs::synchsafe_u32(&h[6..10]) as u64;
        f.seek(SeekFrom::Start(at))?;
        if f.read_exact(&mut h).is_ok() && &h[4..8] == b"ftyp" {
            base = at;
            // such taggers add the old 128-byte tag at the end too, which isn't MP4 either
            f.seek(SeekFrom::End(-128))?;
            if f.read_exact(&mut h).is_ok() && h.starts_with(b"TAG") {
                end = (end - 128).max(base);
            }
        }
    }
    f.seek(SeekFrom::Start(base))?;
    Ok((base, end - base))
}

fn probe(path: &Path) -> Result<ProbeResult, String> {
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut f = File::open(path).map_err(err)?;
    let (base, len) = mp4_after_id3(&mut f).map_err(err)?;
    let src = MediaSourceStream::new(Box::new(Part { f, base, len }), Default::default());
    let mut hint = Hint::new();
    if let Some(e) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(e);
    }
    // enable_gapless: trims MP3 encoder delay/padding (LAME tag) and Ogg Vorbis end-trim
    let fo = FormatOptions { enable_gapless: true, ..Default::default() };
    symphonia::default::get_probe().format(&hint, src, &fo, &MetadataOptions::default()).map_err(|e| format!("{}: {e}", path.display()))
}

impl Decoder {
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_with(path, false)
    }

    fn from_custom(c: crate::codecs::OpenedCustom) -> Self {
        Decoder {
            channels: c.dec.channels(),
            inner: Inner::Custom(c.dec),
            rate: c.rate,
            frames: c.frames,
            tags: c.tags,
            skip: 0,
            conv: ToRate::default(),
            remaining_valid: None,
            gain_note: GainNote::default(),
            native: false,
            cue: None,
            cue_left: None,
        }
    }

    /// The platform's own decoders (Android's MediaCodec), tried when ours can't open a file.
    pub fn set_fallback(f: fn(&Path) -> Result<crate::codecs::OpenedCustom, String>) {
        let _ = FALLBACK.set(f);
    }

    /// `verify`: have the decoder check the file's own checksum (FLAC's MD5), read back by [`Decoder::verify`].
    /// A decoder bug that panics on a strange file makes the file unreadable instead of taking down the player
    /// thread (and every control with it).
    pub fn open_with(path: &Path, verify: bool) -> Result<Self, String> {
        std::panic::catch_unwind(|| Self::open_unguarded(path, verify))
            .unwrap_or_else(|_| Err(format!("{}: the decoder failed on this file", path.display())))
    }

    fn open_unguarded(path: &Path, verify: bool) -> Result<Self, String> {
        if is_url(path) {
            #[cfg(feature = "net")]
            return Self::open_stream(path);
            #[cfg(not(feature = "net"))]
            return Err(format!("{}: streams need player-decode's `net` feature", path.display()));
        }
        if let Some((sheet, n)) = crate::cue::split(path) {
            return Self::open_cue_track(path, &sheet, n, verify);
        }
        let mut d = if let Some(custom) = crate::codecs::try_open_custom(path) {
            let c = custom?;
            Decoder {
                channels: c.dec.channels(),
                inner: Inner::Custom(c.dec),
                rate: c.rate,
                frames: c.frames,
                tags: c.tags,
                skip: 0,
                conv: ToRate::default(),
                remaining_valid: None,
                gain_note: GainNote::default(),
                native: false,
            cue: None,
            cue_left: None,
            }
        } else if is_opus(path) {
            Self::open_opus(path)?
        } else if is_caf(path) {
            match Self::open_caf_opus(path) {
                Ok(dec) => dec,
                Err(_) => Self::open_sym(path, verify)?,
            }
        } else {
            // symphonia takes an MP4's AC-3/E-AC-3 track for AAC and plays silence: those go to the platform first
            let first = FALLBACK.get().filter(|_| dolby_in_container(path)).and_then(|f| f(path).ok());
            if let Some(c) = first {
                Self::from_custom(c)
            } else {
                match Self::open_sym(path, verify) {
                    Ok(d) => d,
                    Err(e) => Self::from_custom(FALLBACK.get().ok_or(e.clone())?(path).map_err(|e2| {
                        crate::log(&format!("platform decoder: {}: {e2}", path.display()));
                        e
                    })?),
                }
            }
        };

        if d.tags.title.is_empty() {
            d.tags.title = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        }
        d.gain_note = GAIN_NOTES.lock().unwrap().get(path).copied().unwrap_or_default();
        recode_tags(path, &mut d.tags);
        Ok(d)
    }

    /// One track of a CUE sheet: the real file, sought to the track's start, ending where the next track begins.
    fn open_cue_track(path: &Path, sheet: &Path, n: u32, verify: bool) -> Result<Self, String> {
        let c = crate::cue::parse(sheet).ok_or_else(|| format!("{}: not a usable cue sheet", sheet.display()))?;
        let (start, end) = c.span(n).ok_or_else(|| format!("{}: no track {n}", sheet.display()))?;
        // a sheet naming a cue (itself, or a loop of them) would recurse until the stack overflows
        if crate::cue::split(&c.file).is_some() || c.file.extension().is_some_and(|e| e.eq_ignore_ascii_case("cue")) {
            return Err(format!("{}: the cue sheet points at a cue sheet", sheet.display()));
        }
        let mut d = Self::open_with(&c.file, verify)?;
        let rate = d.rate as u64;
        let len = match end {
            Some(e) => Some(e.saturating_sub(start) * rate / 1000),
            None => d.frames.map(|f| f.saturating_sub(start * rate / 1000)),
        };
        if start > 0 {
            d.seek(start)?;
        }
        (d.cue, d.cue_left, d.frames) = (Some((start, len)), len, len);
        let t = c.tracks.iter().find(|t| t.n == n).cloned().unwrap_or_default();
        let tags = &mut d.tags;
        tags.title = if t.title.is_empty() { format!("Track {n}") } else { t.title };
        tags.artist = if t.performer.is_empty() { c.performer.clone() } else { t.performer };
        (tags.album, tags.album_artist, tags.track) = (c.album, c.performer, n);
        if !c.genre.is_empty() {
            tags.genre = c.genre;
        }
        if c.year > 0 {
            tags.year = c.year;
        }
        tags.gapless_valid = None;
        d.gain_note = GAIN_NOTES.lock().unwrap().get(path).copied().unwrap_or_default();
        Ok(d)
    }

    /// Internet radio: MP3, AAC, Ogg Vorbis or FLAC over HTTP(S), not seekable, no length.
    #[cfg(feature = "net")]
    fn open_stream(path: &Path) -> Result<Self, String> {
        let url = path.to_string_lossy().into_owned();
        let res = crate::net::stream_agent().get(&url).call().map_err(|e| format!("{url}: {}", crate::net::error_text(&e)))?;
        if !res.status().is_success() {
            return Err(format!("{url}: the station answered {}", res.status()));
        }
        let head = |k: &str| res.headers().get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let (ctype, station) = (head("content-type").to_ascii_lowercase(), head("icy-name"));
        let mut hint = Hint::new();
        hint.with_extension(match () {
            _ if ctype.contains("mpeg") => "mp3",
            _ if ctype.contains("aac") => "aac",
            _ if ctype.contains("ogg") => "ogg",
            _ if ctype.contains("flac") => "flac",
            _ => path.extension().and_then(|e| e.to_str()).unwrap_or("mp3"),
        });
        let src = symphonia::core::io::ReadOnlySource::new(NetReader::new(res.into_body().into_reader()));
        let mss = MediaSourceStream::new(Box::new(src), Default::default());
        let p = symphonia::default::get_probe()
            .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
            .map_err(|e| format!("{url}: {e}"))?;
        let mut d = Self::from_probe(p, path, false)?;
        d.frames = None;
        // the station's name says more than any tag inside the stream
        if !station.is_empty() {
            d.tags.title = station;
        } else if d.tags.title.is_empty() {
            d.tags.title = url.split('/').nth(2).unwrap_or(&url).to_string();
        }
        Ok(d)
    }

    fn open_sym(path: &Path, verify: bool) -> Result<Self, String> {
        let mut d = Self::from_probe(probe(path)?, path, verify)?;
        // an M4A tagged as an MP3: the probe began after that tag
        if d.tags.title.is_empty()
            && let Ok(mut f) = File::open(path)
            && let Ok((base @ 1.., _)) = mp4_after_id3(&mut f)
            && let Ok(mut tag) = crate::codecs::read_at(&mut f, 0, base as usize)
        {
            crate::codecs::parse_id3v2_text(&mut tag, &mut d.tags);
        }
        Ok(d)
    }

    fn from_probe(mut p: ProbeResult, path: &Path, verify: bool) -> Result<Self, String> {
        let t = p.format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL).ok_or_else(|| format!("{}: no audio track", path.display()))?;
        let (track, mut cp) = (t.id, t.codec_params.clone());
        // an MP4 written in fragments says 0, or "unknown" as the highest number there is
        cp.n_frames = cp.n_frames.filter(|&n| n > 0 && n < u64::from(u32::MAX) * 1000);
        let rate = cp.sample_rate.ok_or_else(|| format!("{}: no sample rate", path.display()))?;
        let is_aac = cp.codec == symphonia::core::codecs::CODEC_TYPE_AAC;
        let dec = if is_aac {
            None
        } else {
            Some(symphonia::default::get_codecs().make(&cp, &DecoderOptions { verify }).map_err(|e| format!("{}: {e}", path.display()))?)
        };
        // container tags (Vorbis comments, MP4 atoms) first, then any ID3v2 found ahead of the stream
        let mut tags = Tags::default();
        if let Some(r) = p.format.metadata().current() {
            tags.add_symphonia(r);
        }
        if let Some(r) = p.metadata.get().as_ref().and_then(|m| m.current()) {
            tags.add_symphonia(r);
        }

        let gapless_lead = tags.gapless_lead as usize;
        let mut frames = tags.gapless_valid.or(cp.n_frames);
        // Symphonia 0.5.5's AIFF reader omits `NAME`/`AUTH`/`ANNO`/`ID3 ` metadata and counts SSND's 8-byte
        // `offset`+`blockSize` header toward `n_frames`; fix both from the AIFF chunk headers directly.
        patch_aiff_info(path, &mut frames, &mut tags);
        let remaining_valid = tags.gapless_valid;
        let Some(dec) = dec else {
            return Self::open_aac(p.format, track, &cp, frames, tags, gapless_lead, path);
        };
        let inner = Inner::Sym {
            fmt: p.format,
            dec,
            track,
            tb: cp.time_base,
            buf: None,
            gapless_lead,
        };
        Ok(Decoder { inner, rate, channels: cp.channels.map_or(0, |c| c.count() as u16), frames, tags, skip: gapless_lead, conv: ToRate::default(), remaining_valid, gain_note: GainNote::default(), native: false, cue: None, cue_left: None })
    }

    /// AAC through aac-decoder. The first block is decoded now: HE-AAC sounds at twice the rate the container gives.
    fn open_aac(
        mut fmt: Box<dyn FormatReader>,
        track: u32,
        cp: &symphonia::core::codecs::CodecParameters,
        frames: Option<u64>,
        mut tags: Tags,
        mut gapless_lead: usize,
        path: &Path,
    ) -> Result<Self, String> {
        let core_rate = cp.sample_rate.unwrap_or(44_100);
        let config = (cp.extra_data.clone(), core_rate, cp.channels.map_or(2, |c| c.count() as u8));
        let mut dec = aac_decoder_for(&config).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut first = None;
        for _ in 0..64 {
            let Ok(pkt) = fmt.next_packet() else { break };
            if pkt.track_id() != track {
                continue;
            }
            if let Ok(s) = dec.decode(pkt.buf())
                && !s.is_empty()
            {
                let mut block = Vec::new();
                let ch = crate::adts::wav_order(&s, &mut block);
                first = Some((block, ch, s.sample_rate()));
                break;
            }
        }
        let (block, ch, rate) = first.ok_or_else(|| format!("{}: no AAC audio", path.display()))?;
        // without iTunes' own tag, the MP4's edit list has the encoder's delay and padding, in the container's units
        if let (None, Some(delay), Some(tb)) = (tags.gapless_valid, cp.delay, cp.time_base) {
            let units = |n: u64| n * tb.numer as u64 * rate as u64 / tb.denom as u64;
            gapless_lead = units(delay.into()) as usize;
            tags.gapless_valid = cp.n_frames.zip(cp.padding).map(|(n, pad)| units(n.saturating_sub(u64::from(delay) + u64::from(pad))));
        }
        // the length is in the container's time units: as seconds, then at the rate it really plays
        let frames = match (tags.gapless_valid, cp.n_frames, cp.time_base) {
            (Some(v), ..) => Some(v),
            (None, Some(n), Some(tb)) => Some(n * tb.numer as u64 * rate as u64 / tb.denom as u64),
            (None, Some(n), None) => Some(n * rate as u64 / core_rate as u64),
            _ => frames,
        };
        let remaining_valid = tags.gapless_valid;
        let st = AacState { fmt, dec, track, tb: cp.time_base, gapless_lead, config, rate, block, ch, first: true };
        Ok(Decoder {
            inner: Inner::Aac(Box::new(st)),
            rate,
            channels: ch as u16,
            frames,
            tags,
            skip: gapless_lead,
            conv: ToRate::default(),
            remaining_valid,
            gain_note: GainNote::default(),
            native: false,
            cue: None,
            cue_left: None,
        })
    }

    fn open_opus(path: &Path) -> Result<Self, String> {
        let err = |e: opus_pure::Error| format!("{}: {e}", path.display());
        let r = OggOpusReader::new(BufReader::new(File::open(path).map_err(|e| format!("{}: {e}", path.display()))?)).map_err(err)?;
        let head = r.head();
        let ch = head.channel_count as usize;
        if !(1..=8).contains(&ch) {
            return Err(format!("{}: {ch}-channel Opus is not supported", path.display()));
        }
        let mut tags = Tags::default();
        for c in &r.tags().comments {
            if let Some((k, v)) = c.split_once('=') {
                tags.put(&k.to_ascii_lowercase(), v);
            }
        }
        let dec = if head.mapping_family == 0 {
            OpusCodec::MonoStereo(Box::new(head.decoder(OPUS_RATE).map_err(err)?))
        } else {
            let mut ms = OpusMSDecoder::new(OPUS_RATE, ch, head.mapping_family).map_err(err)?;
            for s in ms.streams_mut() {
                s.gain_q8 = i32::from(head.output_gain_q8);
            }
            // family 1 is Vorbis's layouts; the others' channels have no set places
            OpusCodec::Surround(ms, if head.mapping_family == 1 { vorbis_to_wav(ch) } else { &[] })
        };
        let pre_skip = u64::from(head.pre_skip);
        let trim = Trim::new(head, OPUS_RATE, ch).map_err(err)?;
        let frames = probe_ogg_opus_final_granule(path).map(|gp| gp.saturating_sub(pre_skip));
        let inner = Inner::Opus(Box::new(OpusState { r, dec, trim, ch, block: vec![0.0; MAX_PACKET_SAMPLES * ch] }));
        Ok(Decoder { inner, rate: OPUS_RATE as u32, channels: ch as u16, frames, tags, skip: 0, conv: ToRate::default(), remaining_valid: None, gain_note: GainNote::default(), native: false, cue: None, cue_left: None })
    }

    fn open_caf_opus(path: &Path) -> Result<Self, String> {
        let err = |e: opus_pure::Error| format!("{}: {e}", path.display());
        let r = CafOpusReader::new(BufReader::new(File::open(path).map_err(|e| format!("{}: {e}", path.display()))?)).map_err(err)?;
        let ch = r.head().channel_count as usize;
        let dec = r.head().decoder(OPUS_RATE).map_err(err)?;
        let trim = Trim::new(r.head(), OPUS_RATE, ch).map_err(err)?;
        let frames = {
            let n = r.audio_samples_48k();
            (n > 0).then_some(n)
        };
        let inner = Inner::CafOpus(Box::new(CafOpusState {
            r,
            dec,
            trim,
            ch,
            block: vec![0.0; MAX_PACKET_SAMPLES * ch],
        }));
        Ok(Decoder {
            inner,
            rate: OPUS_RATE as u32,
            channels: ch as u16,
            frames,
            tags: Tags::default(),
            skip: 0,
            conv: ToRate::default(),
            remaining_valid: None,
            gain_note: GainNote::default(),
            native: false,
            cue: None,
            cue_left: None,
        })
    }

    /// The next block of interleaved stereo samples; `None` at the end of the file (or CUE track) or on an
    /// unrecoverable error.
    #[allow(clippy::should_implement_trait)]
    /// The next block of samples; None at the end, or for good once the decoder has panicked on the file.
    pub fn next(&mut self) -> Option<Vec<f32>> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.next_unguarded())) {
            Ok(v) => v,
            Err(_) => {
                crate::log("the decoder failed partway through a file; it ends there");
                self.cue_left = Some(0); // its state is unknown now: nothing more comes out
                None
            }
        }
    }

    fn next_unguarded(&mut self) -> Option<Vec<f32>> {
        if self.cue_left == Some(0) {
            return None;
        }
        let mut v = self.next_block()?;
        // a damaged file of floats can hold infinities and NaN, which would stay in every filter after this
        for s in &mut v {
            *s = if s.is_nan() { 0.0 } else { s.clamp(-16.0, 16.0) };
        }
        if let Some(left) = self.cue_left {
            let ch = if self.native { self.native_channels().max(1) as usize } else { 2 };
            v.truncate((left as usize).saturating_mul(ch).min(v.len()));
            self.cue_left = Some(left - (v.len() / ch) as u64);
        }
        Some(v)
    }

    fn next_block(&mut self) -> Option<Vec<f32>> {
        if let Inner::Custom(c) = &mut self.inner {
            return if self.native { c.next_native() } else { c.next_stereo() };
        }
        if self.remaining_valid == Some(0) {
            return None;
        }
        let mut damaged = 0;
        loop {
            let (x, ch, rate): (&[f32], usize, u32) = match &mut self.inner {
                Inner::Sym { fmt, dec, track, buf, .. } => {
                    let pkt = fmt.next_packet().ok()?;
                    if pkt.track_id() != *track {
                        continue;
                    }
                    let mp3 = dec.codec_params().codec == symphonia::core::codecs::CODEC_TYPE_MP3;
                    let a = match dec.decode(&pkt) {
                        Ok(a) => a,
                        // a corrupt packet: skip it, as every player does
                        Err(Error::DecodeError(_)) => continue,
                        Err(_) => return None,
                    };
                    if a.frames() == 0 {
                        continue;
                    }
                    let spec = *a.spec();
                    let ch = spec.channels.count();
                    // a joined MP3 can change its rate partway
                    let rate = if mp3 { spec.rate } else { self.rate };
                    // most songs: stereo floats, put together right here, in one go
                    if let (AudioBufferRef::F32(a), 2) = (&a, ch)
                        && rate == self.rate
                        && !self.conv.active()
                    {
                        let Some(keep) = kept(&mut self.skip, &mut self.remaining_valid, a.frames()) else { continue };
                        return (!keep.is_empty()).then(|| interleave(&a.chan(0)[keep.clone()], &a.chan(1)[keep]));
                    }
                    if buf.as_ref().is_none_or(|b| b.capacity() < a.capacity() * ch) {
                        *buf = Some(SampleBuffer::new(a.capacity() as u64, spec));
                    }
                    let b = buf.as_mut().unwrap();
                    b.copy_interleaved_ref(a);
                    (b.samples(), ch, rate)
                }
                Inner::Opus(st) => {
                    let OpusState { r, dec, trim, ch, block } = &mut **st;
                    let pkt = match r.read_packet() {
                        Ok(p) => p?,
                        // a damaged page: the ones after it are fine
                        Err(_) if damaged < 50 => {
                            damaged += 1;
                            continue;
                        }
                        Err(_) => return None,
                    };
                    if skip_opus(&mut self.skip, &pkt, trim, *ch) {
                        continue;
                    }
                    let Ok(n) = dec.decode(&pkt.data, block) else { continue };
                    let k = &block[trim.keep_range(&pkt, n * *ch)];
                    (k, *ch, self.rate)
                }
                Inner::CafOpus(st) => {
                    let CafOpusState { r, dec, trim, ch, block } = &mut **st;
                    let pkt = r.read_packet().ok()??;
                    if skip_opus(&mut self.skip, &pkt, trim, *ch) {
                        continue;
                    }
                    let Ok(n) = dec.decode(&pkt.data, MAX_PACKET_SAMPLES, block) else { continue };
                    let k = &block[trim.keep_range(&pkt, n * *ch)];
                    (k, *ch, self.rate)
                }
                Inner::Aac(st) => {
                    let AacState { fmt, dec, track, block, ch, first, rate, .. } = &mut **st;
                    if !std::mem::take(first) {
                        let pkt = fmt.next_packet().ok()?;
                        if pkt.track_id() != *track {
                            continue;
                        }
                        match dec.decode(pkt.buf()) {
                            Ok(s) if s.is_empty() => continue,
                            Ok(s) => (*ch, *rate) = (crate::adts::wav_order(&s, block), s.sample_rate()),
                            // a corrupt packet is silent, as long as the one before: left out, the rest would come too early
                            Err(_) => block.fill(0.0),
                        }
                    }
                    (&block[..], *ch, *rate)
                }
                Inner::Custom(_) => unreachable!(),
            };
            if rate != self.rate || self.conv.active() {
                let out_ch = if self.native { self.channels.max(2) as usize } else { 2 };
                let x = match out_ch {
                    2 => downmix_to_stereo(x, ch),
                    n if n == ch => x.to_vec(),
                    n => vec![0.0; x.len() / ch * n], // set up for the first part's channels
                };
                let mut x = self.conv.convert(&x, out_ch, rate, self.rate);
                let Some(keep) = kept(&mut self.skip, &mut self.remaining_valid, x.len() / out_ch) else { continue };
                x.truncate(keep.end * out_ch);
                x.drain(..keep.start * out_ch);
                return (!x.is_empty()).then_some(x);
            }
            let Some(keep) = kept(&mut self.skip, &mut self.remaining_valid, x.len() / ch) else { continue };
            if keep.is_empty() {
                return None;
            }
            let x = &x[keep.start * ch..keep.end * ch];
            return Some(if self.native && ch > 2 { x.to_vec() } else { downmix_to_stereo(x, ch) });
        }
    }

    /// The channels [`Decoder::next`] gives with `native` set: the file's own, in WAV order.
    pub fn native_channels(&self) -> u16 {
        match &self.inner {
            Inner::Custom(c) => c.native_channels(),
            _ => self.channels.max(2),
        }
    }

    /// Jumps to `ms` from the start (of the CUE track, for one).
    pub fn seek(&mut self, ms: u64) -> Result<(), String> {
        let Some((start, len)) = self.cue else { return self.seek_file(ms) };
        self.seek_file(start + ms)?;
        self.cue_left = len.map(|l| l.saturating_sub(ms * self.rate as u64 / 1000));
        Ok(())
    }

    fn seek_file(&mut self, ms: u64) -> Result<(), String> {
        self.conv = ToRate::default();
        match &mut self.inner {
            Inner::Sym { fmt, dec, track, tb, gapless_lead, .. } => {
                let lead_ms = (*gapless_lead as u64 * 1000) / self.rate.max(1) as u64;
                let adj_ms = ms + lead_ms;
                let time = Time::new(adj_ms / 1000, (adj_ms % 1000) as f64 / 1000.0);
                let s = fmt.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(*track) }).map_err(|e| e.to_string())?;
                dec.reset();
                let d = s.required_ts.saturating_sub(s.actual_ts);
                self.skip = tb.map_or(d, |tb| d * tb.numer as u64 * self.rate as u64 / tb.denom as u64) as usize;
                self.skip += gapless_lead.saturating_sub((lead_ms * self.rate as u64 / 1000) as usize); // the part of a ms
                if let Some(total_valid) = self.tags.gapless_valid {
                    let target_frames = (ms * self.rate as u64) / 1000;
                    self.remaining_valid = Some(total_valid.saturating_sub(target_frames));
                }
            }
            Inner::Opus(st) => {
                let OpusState { r, dec, trim, ch, .. } = &mut **st;
                r.rewind().map_err(|e| e.to_string())?;
                dec.reset().map_err(|e| e.to_string())?;
                *trim = Trim::new(r.head(), OPUS_RATE, *ch).map_err(|e| e.to_string())?;
                self.skip = (ms * self.rate as u64 / 1000) as usize;
            }
            Inner::CafOpus(st) => {
                let CafOpusState { r, dec, trim, ch, .. } = &mut **st;
                r.rewind().map_err(|e| e.to_string())?;
                dec.reset_state().map_err(|e| e.to_string())?;
                *trim = Trim::new(r.head(), OPUS_RATE, *ch).map_err(|e| e.to_string())?;
                self.skip = (ms * self.rate as u64 / 1000) as usize;
            }
            Inner::Aac(st) => {
                let lead_ms = (st.gapless_lead as u64 * 1000) / self.rate.max(1) as u64;
                let adj_ms = ms + lead_ms;
                // a little early (see PREROLL; blocks have 1024 samples, HE-AAC's 2048)
                let early_ms = adj_ms.saturating_sub(crate::adts::PREROLL as u64 * 2_048_000 / self.rate.max(1) as u64);
                let time = Time::new(early_ms / 1000, (early_ms % 1000) as f64 / 1000.0);
                let s = st.fmt.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(st.track) }).map_err(|e| e.to_string())?;
                if s.actual_ts == 0 {
                    st.dec = aac_decoder_for(&st.config)?;
                }
                st.first = false;
                let at = st.tb.map_or(s.actual_ts, |tb| s.actual_ts * tb.numer as u64 * self.rate as u64 / tb.denom as u64);
                self.skip = (ms * self.rate as u64 / 1000 + st.gapless_lead as u64).saturating_sub(at) as usize;
                if let Some(total_valid) = self.tags.gapless_valid {
                    self.remaining_valid = Some(total_valid.saturating_sub(ms * self.rate as u64 / 1000));
                }
            }
            Inner::Custom(c) => {
                c.seek_ms(ms)?;
                self.skip = 0;
            }
        }
        Ok(())
    }

    /// After decoding to the end of a file opened with `verify`: whether its checksum matched (`None`: the format has none).
    pub fn verify(&mut self) -> Option<bool> {
        match &mut self.inner {
            Inner::Sym { dec, .. } => dec.finalize().verify_ok,
            Inner::Opus(_) | Inner::CafOpus(_) | Inner::Custom(_) | Inner::Aac(_) => None,
        }
    }

    /// The ReplayGain multiplier for this track (album gain if `album` and tagged, else track gain), lowered so the
    /// tagged peak does not clip. 1.0 for untagged files.
    pub fn gain(&self, album: bool) -> f32 {
        let t = &self.tags;
        let (g, peak) = if album && t.rg_album.is_some() { (t.rg_album, t.rg_album_peak) } else { (t.rg_track, t.rg_track_peak) };
        let Some(g) = g else { return 1.0 };
        let lin = 10f32.powf(g / 20.0);
        peak.filter(|p| *p > 0.0).map_or(lin, |p| lin.min(1.0 / p))
    }
}

/// Reads `COMM.numSampleFrames` and `NAME`/`AUTH`/`ANNO`/`ID3 ` chunks from `FORM/AIFF` & `AIFC` files.
fn patch_aiff_info(path: &Path, frames: &mut Option<u64>, tags: &mut Tags) {
    let Ok(mut f) = File::open(path) else { return };
    let mut hdr = [0u8; 12];
    if f.read_exact(&mut hdr).is_err() || &hdr[..4] != b"FORM" || !matches!(&hdr[8..12], b"AIFF" | b"AIFC") {
        return;
    }
    let file_len = f.metadata().map(|m| m.len()).unwrap_or(0);
    while let Ok(pos) = f.stream_position() {
        if pos + 8 > file_len {
            break;
        }
        let mut ch = [0u8; 8];
        if f.read_exact(&mut ch).is_err() {
            break;
        }
        let id = &ch[..4];
        let sz = u32::from_be_bytes(ch[4..8].try_into().unwrap()) as u64;
        let body = pos + 8;
        if id == b"COMM" && sz >= 8 {
            let mut comm = [0u8; 8];
            if f.read_exact(&mut comm).is_ok() {
                *frames = Some(u32::from_be_bytes(comm[2..6].try_into().unwrap()) as u64);
            }
        } else if matches!(id, b"NAME" | b"AUTH" | b"ANNO") && sz <= 4096 {
            let mut b = vec![0u8; sz as usize];
            if f.read_exact(&mut b).is_ok() {
                let txt = String::from_utf8_lossy(&b).trim_matches('\0').trim().to_string();
                match id {
                    b"NAME" if tags.title.is_empty() => tags.title = txt,
                    b"AUTH" if tags.artist.is_empty() => tags.artist = txt,
                    b"ANNO" if tags.album.is_empty() => tags.album = txt,
                    _ => {}
                }
            }
        } else if (id == b"ID3 " || id == b"id3 ") && sz <= 256 * 1024 {
            let mut b = vec![0u8; sz as usize];
            if f.read_exact(&mut b).is_ok() {
                crate::codecs::parse_id3v2_text(&mut b, tags);
            }
        }
        let next = body.saturating_add(sz).saturating_add(sz & 1);
        if next <= body || f.seek(SeekFrom::Start(next)).is_err() {
            break;
        }
    }
}

/// Decodes a FLAC/Vorbis `METADATA_BLOCK_PICTURE` base64 string into raw JPEG/PNG bytes.
fn decode_metadata_block_picture(b64: &str) -> Option<Vec<u8>> {
    let raw = base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()?;
    if raw.len() < 32 {
        return None;
    }
    let mime_len = u32::from_be_bytes(raw[4..8].try_into().ok()?) as usize;
    let desc_off = 8usize.checked_add(mime_len)?;
    if desc_off + 4 > raw.len() {
        return None;
    }
    let desc_len = u32::from_be_bytes(raw[desc_off..desc_off + 4].try_into().ok()?) as usize;
    let data_len_off = desc_off.checked_add(4)?.checked_add(desc_len)?.checked_add(16)?;
    if data_len_off + 4 > raw.len() {
        return None;
    }
    let data_len = u32::from_be_bytes(raw[data_len_off..data_len_off + 4].try_into().ok()?) as usize;
    let img_off = data_len_off + 4;
    if img_off.checked_add(data_len)? > raw.len() || data_len == 0 {
        return None;
    }
    Some(raw[img_off..img_off + data_len].to_vec())
}

/// Lyrics stored in the file's tags (ID3 USLT, Vorbis LYRICS / UNSYNCEDLYRICS, MP4 ©lyr), as written.
pub fn embedded_lyrics(path: &Path) -> Option<String> {
    const KEYS: [&str; 4] = ["LYRICS", "UNSYNCEDLYRICS", "USLT", "©lyr"];
    if is_opus(path) {
        let r = OggOpusReader::new(BufReader::new(File::open(path).ok()?)).ok()?;
        return KEYS.iter().find_map(|k| r.tags().get(k)).map(str::to_string).filter(|t| !t.trim().is_empty());
    }
    let mut p = probe(path).ok()?;
    let find = |r: &MetadataRevision| {
        r.tags()
            .iter()
            .find(|t| t.std_key == Some(StandardTagKey::Lyrics) || KEYS.iter().any(|k| t.key.eq_ignore_ascii_case(k)))
            .map(|t| t.value.to_string())
            .filter(|t| !t.trim().is_empty())
    };
    let from_format = p.format.metadata().current().and_then(find);
    from_format.or_else(|| p.metadata.get().as_ref().and_then(|m| m.current()).and_then(find))
}

/// Look in the track's folder (cover.jpg…) before its embedded picture; the UI sets it from the `art_folder_first` setting.
/// An MP4 or Matroska file whose audio track is AC-3 or E-AC-3 (by its sample entry or codec id near the start).
fn dolby_in_container(path: &Path) -> bool {
    let mut head = vec![0u8; 256 << 10];
    let n = File::open(path).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
    let h = &head[..n];
    [&b"ac-3"[..], b"ec-3", b"A_AC3", b"A_EAC3"].iter().any(|k| h.windows(k.len()).any(|w| w == *k))
}

type Opener = fn(&Path) -> Result<crate::codecs::OpenedCustom, String>;
static FALLBACK: std::sync::OnceLock<Opener> = std::sync::OnceLock::new();

pub static FOLDER_ART_FIRST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The track's picture as encoded bytes (JPEG/PNG): embedded art (ID3/MP4/FLAC/Vorbis/Opus) and an image in its folder,
/// in the order FOLDER_ART_FIRST picks.
/// Covers the user picked by hand: a folder (album) → an image file the app keeps. They win over everything.
pub static ART_OVERRIDES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, std::path::PathBuf>>> =
    std::sync::LazyLock::new(Default::default);

pub fn art(path: &Path) -> Option<Vec<u8>> {
    // a CUE track's cover is the album file's
    let real = crate::cue::split(path).and_then(|(sheet, _)| crate::cue::parse(&sheet)).map(|c| c.file);
    let path = real.as_deref().unwrap_or(path);
    let picked = path.parent().and_then(|f| ART_OVERRIDES.lock().unwrap().get(f).cloned());
    if let Some(bytes) = picked.and_then(|img| std::fs::read(img).ok()) {
        return Some(bytes);
    }
    if FOLDER_ART_FIRST.load(std::sync::atomic::Ordering::Relaxed) {
        folder_art(path).or_else(|| embedded_art(path))
    } else {
        embedded_art(path).or_else(|| folder_art(path))
    }
}

fn embedded_art(path: &Path) -> Option<Vec<u8>> {
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("wma")) {
        return crate::wma::picture(path);
    }
    if is_opus(path) {
        if let Ok(f) = File::open(path)
            && let Ok(r) = OggOpusReader::new(BufReader::new(f))
            && let Some(pic) = r.tags().get("METADATA_BLOCK_PICTURE").and_then(decode_metadata_block_picture)
        {
            return Some(pic);
        }
    } else if let Ok(mut p) = probe(path) {
        let first = |r: &MetadataRevision| {
            r.visuals().first().map(|v| v.data.to_vec()).or_else(|| {
                r.tags()
                    .iter()
                    .find(|t| t.key.eq_ignore_ascii_case("METADATA_BLOCK_PICTURE"))
                    .and_then(|t| decode_metadata_block_picture(&t.value.to_string()))
            })
        };
        return p.format.metadata().current().and_then(first).or_else(|| p.metadata.get().as_ref().and_then(|m| m.current()).and_then(first));
    }
    None
}

fn folder_art(path: &Path) -> Option<Vec<u8>> {
    let mut imgs: Vec<_> = std::fs::read_dir(path.parent()?)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()).is_some_and(|x| matches!(x.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png")))
        .collect();
    let rank = |p: &std::path::PathBuf| {
        let n = p.file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        ["cover", "folder", "front", "album"].iter().position(|k| n.contains(k)).unwrap_or(9)
    };
    imgs.sort_by_key(rank);
    std::fs::read(imgs.first()?).ok()
}

/// Opus 5.1 comes out in WAV order: a tone put on each speaker in turn is loudest where that speaker belongs.
#[cfg(test)]
#[test]
fn opus_surround_is_put_in_wav_order() {
    // Vorbis order: L C R Ls Rs LFE; where each belongs in WAV order (L R C LFE Ls Rs)
    for (from, to) in [(0, 0), (1, 2), (2, 1), (3, 4), (4, 5), (5, 3)] {
        let mut enc = opus_pure::OpusMSEncoder::new(48_000, 6, 1, opus_pure::Application::Audio).unwrap();
        let mut dec = OpusCodec::Surround(OpusMSDecoder::new(48_000, 6, 1).unwrap(), vorbis_to_wav(6));
        let (mut pkt, mut block, mut e) = (vec![0u8; 20_000], vec![0f32; MAX_PACKET_SAMPLES * 6], [0f32; 6]);
        for k in 0..10 {
            let mut pcm = vec![0f32; 960 * 6];
            for i in 0..960 {
                pcm[i * 6 + from] = ((k * 960 + i) as f32 * std::f32::consts::TAU * 80.0 / 48_000.0).sin() * 0.5;
            }
            let n = enc.encode(&pcm, 960, &mut pkt).unwrap();
            let n = dec.decode(&pkt[..n], &mut block).unwrap();
            block[..n * 6].chunks_exact(6).for_each(|f| f.iter().zip(&mut e).for_each(|(x, e)| *e += x * x));
        }
        let loudest = (0..6).max_by(|a, b| e[*a].total_cmp(&e[*b])).unwrap();
        assert_eq!(loudest, to, "Vorbis channel {from}: {e:?}");
    }
}

/// What decoding costs, in ns per frame of output, and a fingerprint of the exact samples: a quicker decoder has to give
/// the same one, in every channel of a surround song. Decodes every song in the folder `SONGS` (`--ignored --nocapture`; on the phone, `taskset 1` for a small
/// core). Fingerprints only compare on the same kind of machine.
#[cfg(test)]
#[test]
#[ignore]
fn decode_cost() {
    let dir = std::env::var("SONGS").expect("SONGS=<folder>");
    let mut songs: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    songs.sort();
    for song in songs {
        let (mut best, mut print, mut frames) = (f64::MAX, 0, 0);
        for _ in 0..3 {
            let mut d = Decoder::open(&song).unwrap();
            d.native = true;
            (print, frames) = (0xcbf2_9ce4_8422_2325u64, 0);
            let mut spent = std::time::Duration::ZERO;
            loop {
                let t = std::time::Instant::now();
                let Some(pcm) = d.next() else { break };
                spent += t.elapsed();
                frames += pcm.len() / d.native_channels() as usize;
                print = pcm.iter().fold(print, |h, x| (h ^ x.to_bits() as u64).wrapping_mul(0x100_0000_01b3));
            }
            best = best.min(spent.as_nanos() as f64 / frames.max(1) as f64);
        }
        println!("{:<24} {best:7.1} ns/frame  {frames:>9} frames  {print:016x}", song.file_name().unwrap().to_string_lossy());
    }
}
