//! The play engine. One thread owns the decoder and the output stream and takes [`Cmd`]s over a channel; the cpal/AAudio
//! callback drains a shared buffer that the thread keeps about a second ahead. Tracks at the same sample rate share
//! one stream, so an album plays gaplessly; a rate change reopens the stream at the new rate, so Android does the
//! resampling and bit-perfect paths stay possible, unless in-app resampling is on ([`Cmd::SetOwnResampler`]): then the
//! stream stays at one rate and [`StereoResampler`] converts each song, with no gap at a rate change.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::decode::{Decoder, Tags};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Stopped,
    Playing,
    Paused,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

impl Repeat {
    pub fn cycle(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::All => "All",
            Self::One => "One",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReplayGainMode {
    Off,
    #[default]
    Auto,
    Track,
    Album,
}

impl ReplayGainMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Track => "track",
            Self::Album => "album",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "0" | "off" => Self::Off,
            "track" => Self::Track,
            "album" => Self::Album,
            _ => Self::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Auto => "Auto",
            Self::Track => "Track",
            Self::Album => "Album",
        }
    }
}

/// Emitted whenever a track finishes or is skipped so the library can record play counts / mood cooldowns.
#[derive(Clone, Debug)]
pub struct TrackOutcome {
    pub path: String,
    pub played_ms: u64,
    pub dur_ms: u64,
    pub manual_skip: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    /// Bumped on every change of track, queue, settings or state (not on position, which [`Engine::status`] computes fresh).
    pub seq: u64,
    /// Bumped ONLY when the queue track list or order changes (so UI & Android Auto avoid reloading 3,000+ rows on Play/Pause).
    pub queue_seq: u64,
    pub state: State,
    pub index: usize,
    pub queue_len: usize,
    pub pos_ms: u64,
    pub dur_ms: u64,
    pub path: String,
    pub tags: Tags,
    pub repeat: Repeat,
    pub replay_gain: bool,
    pub rg_mode: ReplayGainMode,
    pub prevent_clipping: bool,
    pub preamp_db: f32,
    /// Gain for files with no ReplayGain tags, while ReplayGain is on.
    pub untagged_db: f32,
    /// Silence added between tracks, ms.
    pub gap_ms: u32,
    /// Bumped each time playback runs off the end of the queue (not a sleep-timer stop).
    pub queue_ended: u64,
    /// A queue replaced by a new one can be brought back (RestorePrevious).
    pub has_previous: bool,
    /// Times the current song will still play again before the queue moves on.
    pub repeat_left: u32,
    /// Sleep timer by songs: how many more songs start before it stops (0 = off).
    pub stop_after_songs: u32,
    /// A–B loop on the current song, ms.
    pub ab_loop: Option<(u64, u64)>,
    pub gapless: bool,
    pub skip_silence: bool,
    /// Sleep timer "end of track": stop when the current track ends.
    pub stop_after_current: bool,
    pub smooth_fade: bool,
    /// Cross-track crossfade duration in milliseconds (`0` = Off, `500 ..= 12_000` = active overlap).
    pub crossfade_ms: u32,
    pub album_gain: bool,
    pub applied_gain_db: f32,
    /// Playback speed (1 = normal; 0 is read as 1) and pitch shift in semitones.
    pub tempo: f32,
    pub pitch: f32,
    /// The playing song's own speed (0 = none, the player's speed applies).
    pub song_speed: f32,
    /// Live 12-band audio level envelope (0.0 ..= 1.0) for the Now Playing spectrum visualizer.
    pub bars: [f32; 12],
    /// The last file or output that failed, for the UI.
    pub error: String,
    start: u64,
    base_ms: u64,
    /// The output's rate.
    pub rate: u32,
    /// The playing file's own sample rate and channel count (0 = not known).
    pub src_rate: u32,
    pub src_channels: u16,
}

pub enum Cmd {
    /// Replace the queue and play from this index (track ReplayGain by default).
    Queue(Vec<PathBuf>, usize),
    /// Replace the queue with explicit album-gain flag.
    QueueMode {
        paths: Vec<PathBuf>,
        index: usize,
        album: bool,
    },
    /// Jump to an index inside the existing queue.
    JumpTo(usize),
    /// Remove an item from the existing queue.
    RemoveAt(usize),
    /// Play the current song this many more times, then carry on (0 cancels). Any skip cancels it.
    RepeatTimes(u32),
    /// Loop the current song between A and B (ms); None ends the loop. A track change ends it too.
    SetAbLoop(Option<(u64, u64)>),
    /// A song's start and end markers (ms, 0 = none), for the one playing: it ends there as if the file did, and starts
    /// there when it's played again (repeat).
    SetMarks { path: String, start: u64, end: u64 },
    /// Swap back to the queue the last Queue/QueueMode replaced, at the song and place it was left.
    RestorePrevious,
    /// Move a queue entry (drag to reorder); what's playing keeps playing.
    Move { from: usize, to: usize },
    /// Add a track either right after the current track (`play_next = true`) or at the end of the queue.
    Enqueue {
        path: PathBuf,
        play_next: bool,
    },
    /// Shuffle the remaining items in the queue while keeping the currently playing track at index 0.
    Reshuffle,
    SetRepeat(Repeat),
    SetReplayGain(bool),
    SetReplayGainMode(ReplayGainMode),
    SetPreventClipping(bool),
    SetPreampDb(f32),
    /// ReplayGain's gain for files without ReplayGain tags.
    SetUntaggedDb(f32),
    /// Silence between tracks (0 = none).
    SetGapMs(u32),
    SetGapless(bool),
    /// Drop silence at the start and end of tracks.
    SetSkipSilence(bool),
    /// Stop when the current track ends (sleep timer); cleared by the stop.
    StopAfterCurrent(bool),
    /// Sleep timer by songs: stop after this song and n-1 more (0 cancels).
    StopAfterSongs(u32),
    SetSmoothFade(bool),
    /// Speed (0.5..=2.0, pitch kept) and pitch shift in semitones (-12..=12).
    SetSpeed { tempo: f32, pitch: f32 },
    /// Resample in the app (the output stays at one rate, so songs at different rates play on without a gap)
    /// instead of reopening the output at each song's rate and letting Android resample.
    SetOwnResampler(bool),
    /// Length of the pause/stop fade-out and the resume fade-in (with smooth fade on), 50..=1000 ms.
    SetPauseFadeMs(u32),
    SetCrossfadeMs(u32),
    /// Load a saved queue and position without auto-starting audio playback (`Paused` / ready state).
    RestoreSession {
        paths: Vec<PathBuf>,
        index: usize,
        pos_ms: u64,
    },
    Play,
    Pause,
    Stop,
    Next,
    /// Restart the track, or go to the one before if it is in its first 3 s.
    Prev,
    Seek(u64),
}

struct Shared {
    buf: Mutex<VecDeque<f32>>,
    /// Frames the output has taken from `buf`; only changed with `buf` locked.
    played: AtomicU64,
    /// Set by the output's error callback: the device went away (a route change), reopen the stream.
    lost: AtomicBool,
    status: Mutex<Status>,
    queue_mirror: Mutex<Vec<PathBuf>>,
    outcomes: Mutex<Vec<TrackOutcome>>,
    bars_bits: [AtomicU32; 12],
    /// The loudest output sample since it was last read (f32 bits; positive floats order like their bits).
    out_peak: AtomicU32,
    /// Left/right balance, -1 (left only) to 1 (right only), as f32 bits; applied at the output so it acts at once.
    balance_bits: AtomicU32,
    /// Fold the output to mono (one earbud, a mono speaker).
    mono: AtomicBool,
    /// Ask Android for the offloaded output (battery saver): the DSP holds seconds of audio and the CPU sleeps.
    offload: AtomicBool,
    /// The last output opened was an offloaded one.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    offloaded: AtomicBool,
    /// The sample format a bit-perfect USB output wants (Android `AudioFormat` encodings): 0 = our float, 2 =
    /// 16-bit, 22 = 32-bit integer. The mixer is bypassed only when the stream matches the DAC's mode exactly.
    out_fmt: std::sync::atomic::AtomicI32,
    /// Counts [`Engine::reopen_output`] calls: the platform has set the DAC up (bit-perfect crossfade waits for it).
    fmt_gen: AtomicU64,
    /// "Surround output": songs with more than two channels play through all of them where the output has them.
    surround: AtomicBool,
    /// The output's channel count: 2, or 6/8 while a surround song plays.
    out_ch: std::sync::atomic::AtomicUsize,
    /// Frames handed to the output that it hasn't played yet (offloaded: seconds), so the position is what's heard.
    unheard: AtomicU64,
    /// Frames handed to the open output, silence included, and where in that count the last sound ended.
    given: AtomicU64,
    sound_end: AtomicU64,
    /// Offloaded, the output takes seconds at a time, so `heard` moves in steps: what it was when last looked at, and
    /// when. The position counts on from there.
    heard_at: Mutex<Option<(u64, Instant)>>,
    /// Stutter clues: callbacks that ran out of buffered audio partway, and that found `buf` locked by another thread.
    dry: AtomicU64,
    contended: AtomicU64,
    /// Equalizer and limiter, run on the output.
    dsp: Mutex<crate::dsp::Dsp>,
    cv: Condvar,
}

impl Default for Shared {
    fn default() -> Self {
        Shared {
            buf: Mutex::new(VecDeque::new()),
            played: AtomicU64::new(0),
            offload: AtomicBool::new(false),
            offloaded: AtomicBool::new(false),
            surround: AtomicBool::new(false),
            out_fmt: std::sync::atomic::AtomicI32::new(0),
            fmt_gen: AtomicU64::new(0),
            out_ch: std::sync::atomic::AtomicUsize::new(2),
            unheard: AtomicU64::new(0),
            given: AtomicU64::new(0),
            sound_end: AtomicU64::new(0),
            heard_at: Mutex::new(None),
            dry: AtomicU64::new(0),
            contended: AtomicU64::new(0),
            lost: AtomicBool::new(false),
            status: Mutex::new(Status {
                replay_gain: true,
                rg_mode: ReplayGainMode::Auto,
                prevent_clipping: true,
                preamp_db: 0.0,
                untagged_db: 0.0,
                gap_ms: 0,
                queue_ended: 0,
                has_previous: false,
                repeat_left: 0,
                stop_after_songs: 0,
                ab_loop: None,
                gapless: true,
                skip_silence: false,
                stop_after_current: false,
                smooth_fade: true,
                ..Status::default()
            }),
            queue_mirror: Mutex::new(Vec::new()),
            outcomes: Mutex::new(Vec::new()),
            bars_bits: std::array::from_fn(|_| AtomicU32::new(0)),
            out_peak: AtomicU32::new(0),
            balance_bits: AtomicU32::new(0f32.to_bits()),
            mono: AtomicBool::new(false),
            dsp: Mutex::new(crate::dsp::Dsp::default()),
            cv: Condvar::new(),
        }
    }
}

// shared with the converter
pub use player_encode::StereoResampler;
// the log hook lives in player-decode, so the decoders and the engine share it
pub use player_decode::{log, set_log};

pub struct Engine {
    tx: Sender<Cmd>,
    sh: Arc<Shared>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        #[cfg(target_os = "android")]
        crate::decode::Decoder::set_fallback(crate::mediacodec::open);
        let sh = Arc::new(Shared::default());
        let (tx, rx) = mpsc::channel();
        let s = sh.clone();
        std::thread::Builder::new().name("engine".into()).spawn(move || Run::new(s).run(rx)).expect("spawn engine thread");
        Engine { tx, sh }
    }

    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }

    pub fn status(&self) -> Status {
        snapshot(&self.sh)
    }

    /// Left/right balance from -1 (left only) to 1 (right only); takes effect at once.
    pub fn set_balance(&self, b: f32) {
        self.sh.balance_bits.store(b.clamp(-1.0, 1.0).to_bits(), Relaxed);
    }

    pub fn set_mono(&self, on: bool) {
        self.sh.mono.store(on, Relaxed);
    }

    /// Surround output (5.1/7.1 to an HDMI TV or receiver); takes effect from the next song.
    pub fn set_surround(&self, on: bool) {
        self.sh.surround.store(on, Relaxed);
    }

    /// Opens the output again in this sample format (an Android `AudioFormat` encoding, 0 = float): bit-perfect USB
    /// was set (or cleared) for the playing rate.
    pub fn reopen_output(&self, format: i32) {
        // from float to float there's nothing to reopen
        if self.sh.out_fmt.swap(format, Relaxed) != format || format != 0 {
            self.sh.lost.store(true, Relaxed);
        }
        self.sh.fmt_gen.fetch_add(1, Relaxed);
    }

    /// Battery saver output (Android's offloaded path); takes effect by reopening the output.
    pub fn set_offload(&self, on: bool) {
        if self.sh.offload.swap(on, Relaxed) != on {
            self.sh.lost.store(true, Relaxed);
        }
    }

    /// Crossfeed, wider stereo or vocal reduction after the equalizer; takes effect at once.
    pub fn set_stereo(&self, m: crate::dsp::Stereo) {
        self.sh.dsp.lock().unwrap().set_stereo(m);
    }

    pub fn stereo(&self) -> crate::dsp::Stereo {
        self.sh.dsp.lock().unwrap().stereo()
    }

    /// Equalizer bands, shelves and on/off; takes effect at once.
    pub fn set_eq(&self, s: crate::dsp::EqSettings) {
        self.sh.dsp.lock().unwrap().set(s);
    }

    /// Live level at each EQ band (0..1); measuring runs only while this keeps being asked for.
    pub fn spectrum(&self) -> [f32; 10] {
        self.sh.dsp.lock().unwrap().spectrum()
    }

    /// Headphone correction (AutoEQ); `None` turns it off.
    pub fn set_custom_bands(&self, b: Option<crate::dsp::EqBands>) {
        self.sh.dsp.lock().unwrap().set_custom_bands(b);
    }

    pub fn custom_bands(&self) -> Option<crate::dsp::EqBands> {
        self.sh.dsp.lock().unwrap().custom_bands().cloned()
    }

    pub fn set_parametric(&self, p: Option<crate::dsp::ParametricEq>) {
        self.sh.dsp.lock().unwrap().set_parametric(p);
    }

    pub fn parametric_name(&self) -> Option<String> {
        self.sh.dsp.lock().unwrap().parametric().map(|p| p.name.clone())
    }

    pub fn set_reverb(&self, p: crate::dsp::ReverbPreset) {
        self.sh.dsp.lock().unwrap().set_reverb(p);
    }

    pub fn reverb(&self) -> crate::dsp::ReverbPreset {
        self.sh.dsp.lock().unwrap().reverb()
    }

    pub fn eq(&self) -> crate::dsp::EqSettings {
        self.sh.dsp.lock().unwrap().settings()
    }

    /// Compression for noisy places; takes effect at once.
    pub fn set_compress(&self, on: bool) {
        self.sh.dsp.lock().unwrap().set_compress(on);
    }

    pub fn compress(&self) -> bool {
        self.sh.dsp.lock().unwrap().compress()
    }

    /// Snapshot of the current play queue paths.
    pub fn queue(&self) -> Vec<PathBuf> {
        self.sh.queue_mirror.lock().unwrap().clone()
    }

    /// Drains any completed/skipped track outcomes recorded since the last poll.
    pub fn drain_outcomes(&self) -> Vec<TrackOutcome> {
        std::mem::take(&mut *self.sh.outcomes.lock().unwrap())
    }

    /// Wakes everyone in [`Engine::wait`]: something shown beside the status changed (a like).
    pub fn nudge(&self) {
        self.sh.status.lock().unwrap().seq += 1;
        self.sh.cv.notify_all();
    }

    /// Waits up to `timeout` for the status to move past `seq`, then returns it.
    pub fn wait(&self, seq: u64, timeout: Duration) -> Status {
        let g = self.sh.status.lock().unwrap();
        drop(self.sh.cv.wait_timeout_while(g, timeout, |s| s.seq == seq).unwrap());
        self.status()
    }
}

/// `played`, less what the output holds but hasn't played yet.
fn heard(sh: &Shared) -> u64 {
    sh.played.load(Relaxed).saturating_sub(sh.unheard.load(Relaxed))
}

fn snapshot(sh: &Shared) -> Status {
    let mut s = sh.status.lock().unwrap().clone();
    if s.state != State::Stopped && s.rate > 0 {
        let tempo = if s.song_speed > 0.0 { s.song_speed as f64 } else if s.tempo > 0.0 { s.tempo as f64 } else { 1.0 };
        let at = sh.heard_at.lock().unwrap().filter(|_| s.state == State::Playing);
        let heard = at.map_or_else(|| heard(sh), |(h, t)| h + (t.elapsed().as_secs_f64().min(1.0) * s.rate as f64) as u64);
        // at 1.5× speed each second of output is 1.5 s of the song
        s.pos_ms = s.base_ms + (heard.saturating_sub(s.start) as f64 * 1000.0 / s.rate as f64 * tempo) as u64;
    }
    if s.state == State::Playing {
        for (i, b) in sh.bars_bits.iter().enumerate() {
            s.bars[i] = f32::from_bits(b.load(Relaxed));
        }
    } else {
        s.bars = [0.0; 12];
    }
    s
}

struct Track {
    index: usize,
    /// The frame count of `played` at which this track starts.
    start: u64,
    /// Where in the song that is, ms.
    base_ms: u64,
    path: String,
    tags: Tags,
    dur_ms: u64,
    gain_lin: f32,
    song_speed: f32,
    src_rate: u32,
    src_channels: u16,
}

impl Track {
    fn new(index: usize, path: &std::path::Path, d: &Decoder, start: u64, base_ms: u64, gain_lin: f32) -> Self {
        let dur_ms = d.frames.map_or(0, |f| f * 1000 / d.rate.max(1) as u64);
        Track {
            index,
            start,
            base_ms,
            path: path.to_string_lossy().into_owned(),
            tags: d.tags.clone(),
            dur_ms,
            gain_lin,
            song_speed: d.gain_note.speed,
            src_rate: d.rate,
            src_channels: d.channels,
        }
    }
}

/// Normalised songs play at -14 LUFS instead of ReplayGain's -18.
pub const NORMALISED_LIFT_DB: f32 = 4.0;

fn compute_gain(d: &Decoder, rg_mode: ReplayGainMode, album_ctx: bool, prevent_clipping: bool, preamp_db: f32, untagged_db: f32) -> f32 {
    let preamp_lin = 10f32.powf(preamp_db.clamp(-18.0, 12.0) / 20.0);
    let use_album = match rg_mode {
        ReplayGainMode::Off => return preamp_lin * 10f32.powf(d.gain_note.user_db / 20.0),
        ReplayGainMode::Auto => album_ctx,
        ReplayGainMode::Track => false,
        ReplayGainMode::Album => true,
    };
    let t = &d.tags;
    let (g, peak) = if use_album && t.rg_album.is_some() {
        (t.rg_album, t.rg_album_peak)
    } else {
        (t.rg_track.or(t.rg_album), t.rg_track_peak.or(t.rg_album_peak))
    };
    // untagged: the app's own loudness measurement if it has one, else the "untagged" setting
    // ReplayGain and our own scan aim at -18 LUFS, 8-10 dB under today's masters and other players, and quiet
    // sounds thin; +4 dB brings normalised songs to -14 LUFS (Spotify, YouTube). The output limiter takes the peaks.
    let base_db = g.or(d.gain_note.scanned_db).map_or(untagged_db, |db| db + NORMALISED_LIFT_DB) + d.gain_note.user_db;
    let lin = 10f32.powf(base_db / 20.0) * preamp_lin;
    if prevent_clipping {
        peak.filter(|&p| p > 0.0).map_or(lin, |p| lin.min(1.0 / p))
    } else {
        lin
    }
}

/// Crossfade curve: 0 equal power (steady loudness), 1 linear (a slight dip in the middle), 2 dip (the old song
/// fades out over the first half, then the new one fades in).
pub static CROSSFADE_STYLE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
pub const CROSSFADE_STYLES: [&str; 3] = ["Smooth", "Linear", "Out, then in"];
/// Beat-matched crossfades: the next song starts so its beats land on the old one's, when their tempos are close (#185).
pub static BEAT_MATCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Smart fades: drops the outgoing tail's closing silence and the incoming song's opening silence (below about
/// -50 dB), so the crossfade overlaps music rather than a quiet ending with a quiet start.
pub fn trim_fade_silence(tail: &mut Vec<f32>, incoming: &mut Vec<f32>) {
    const QUIET: f32 = 0.003;
    let end = tail.iter().rposition(|x| x.abs() > QUIET).map_or(0, |i| (i / 2 + 1) * 2);
    tail.truncate(end);
    let start = incoming.iter().position(|x| x.abs() > QUIET).map_or(incoming.len(), |i| i / 2 * 2);
    incoming.drain(..start);
}

/// (incoming, outgoing) weights at `t` (0..1) through a crossfade.
fn crossfade_weights(t: f32) -> (f32, f32) {
    match CROSSFADE_STYLE.load(Relaxed) {
        1 => (t, 1.0 - t),
        2 => ((t * 2.0 - 1.0).clamp(0.0, 1.0), (1.0 - t * 2.0).clamp(0.0, 1.0)),
        _ => (t * std::f32::consts::FRAC_PI_2).sin_cos(),
    }
}

/// Cross-track mix through the [`CROSSFADE_STYLE`] curve: blends the outgoing tail `tail` (`1.0 -> 0.0`) with `incoming` (`0.0 -> 1.0`)
/// in-place in `tail`, returning any unmixed trailing samples from `incoming` if `incoming.len() > tail.len()`.
pub fn mix_crossfade_tail<'a>(tail: &mut [f32], incoming: &'a [f32]) -> &'a [f32] {
    let tail_frames = tail.len() / 2;
    let in_frames = incoming.len() / 2;
    let mix_frames = tail_frames.min(in_frames);
    if mix_frames > 0 {
        let inv = 1.0 / mix_frames as f32;
        for k in 0..mix_frames {
            let (w_in, w_out) = crossfade_weights((k as f32 + 0.5) * inv);
            let base = k * 2;
            tail[base] = tail[base] * w_out + incoming[base] * w_in;
            tail[base + 1] = tail[base + 1] * w_out + incoming[base + 1] * w_in;
        }
    }
    // If incoming was shorter than tail, gently fade the remaining tail frames down to silence.
    if in_frames < tail_frames {
        let rem = tail_frames - in_frames;
        for j in 0..rem {
            let w = 1.0 - (j as f32 + 0.5) / rem as f32;
            let base = (in_frames + j) * 2;
            tail[base] *= w;
            tail[base + 1] *= w;
        }
        &[]
    } else {
        &incoming[mix_frames * 2..]
    }
}

struct Run {
    sh: Arc<Shared>,
    queue: Vec<PathBuf>,
    queue_seq: u64,
    /// (current index, where the next "play next" goes): taps in a row keep their order
    play_next_at: Option<(usize, usize)>,
    state: State,
    repeat: Repeat,
    rg_mode: ReplayGainMode,
    prevent_clipping: bool,
    preamp_db: f32,
    untagged_db: f32,
    gap_ms: u32,
    /// The queue before the last replace: paths, index, position, album gain.
    previous: Option<(Vec<PathBuf>, usize, u64, bool)>,
    repeat_left: u32,
    stop_after_songs: u32,
    /// A–B loop: the song it was set on, A and B in ms.
    ab: Option<(String, u64, u64)>,
    /// The playing song's saved markers: its path, where it starts and where it ends, ms (0 = not set).
    marks: Option<(String, u64, u64)>,
    /// The song Stop ended: counted as played once something else starts, not if Play goes on with it (it was counted
    /// and scrobbled twice).
    unfinished: Option<TrackOutcome>,
    gapless: bool,
    skip_silence: bool,
    stop_after_current: bool,
    /// The decoder is still at its track's opening (skip-silence trims it).
    lead_trim: bool,
    /// Silent audio held back until sound resumes; dropped at the end of a track (skip silence).
    quiet: Vec<f32>,
    smooth_fade: bool,
    pause_fade_ms: u32,
    crossfade_ms: u32,
    album_gain: bool,
    cur_gain: f32,
    fade_in_rem: usize,
    fade_in_total: usize,
    out: Option<Out>,
    dec: Option<Decoder>,
    resamp: Option<StereoResampler>,
    tempo: f32,
    pitch: f32,
    /// Speed and pitch stages, built for `speed_rate` on first use; `None` when both are normal or after a reset.
    stretch: Option<crate::dsp::TimeStretch>,
    pitch_rs: Option<StereoResampler>,
    speed_rate: u32,
    /// The tempo the stretch stage was built for.
    speed_built: f32,
    /// Resample in the app rather than reopening the output per rate ([`Cmd::SetOwnResampler`]).
    own_resampler: bool,
    /// Lookahead staging tail (up to `crossfade_ms` of stereo output samples) held before `sh.buf` so track EOF
    /// can mix seamlessly with the incoming track without relying on header duration estimates.
    hold: VecDeque<f32>,
    /// The queue index `dec` is decoding (ahead of `index` across a gapless boundary).
    dec_index: usize,
    /// The queue index being heard.
    index: usize,
    /// Frames pushed into `buf` (in `played`'s count).
    pushed: u64,
    /// Tracks decoded behind the current one on the same stream, not yet reached by the output.
    next: VecDeque<Track>,
    /// How many songs have ended since the last audio went to the output.
    silent_songs: usize,
    /// Where to pick up after a faded pause (the fade dropped the audio decoded past it).
    resume_at: Option<u64>,
    /// The track (index, start) whose output level is in the log (once, 3 s in: a silent build shows up in logcat).
    level_logged: Option<(usize, u64)>,
    /// (dry, contended, output xruns) when last logged.
    glitches: (u64, u64, u64),
}

/// Pause/stop fade-out, and the manual-skip blend when crossfade is off.
const FADE_MS: u32 = 150;

impl Run {
    fn new(sh: Arc<Shared>) -> Self {
        Run {
            sh,
            queue: Vec::new(),
            play_next_at: None,
            queue_seq: 0,
            state: State::Stopped,
            repeat: Repeat::Off,
            rg_mode: ReplayGainMode::Auto,
            prevent_clipping: true,
            preamp_db: 0.0,
            untagged_db: 0.0,
            gap_ms: 0,
            previous: None,
            repeat_left: 0,
            stop_after_songs: 0,
            ab: None,
            marks: None,
            unfinished: None,
            gapless: true,
            skip_silence: false,
            stop_after_current: false,
            lead_trim: false,
            quiet: Vec::new(),
            smooth_fade: true,
            pause_fade_ms: FADE_MS,
            crossfade_ms: 0,
            album_gain: false,
            cur_gain: 1.0,
            fade_in_rem: 0,
            fade_in_total: 0,
            silent_songs: 0,
            resume_at: None,
            level_logged: None,
            glitches: (0, 0, 0),
            out: None,
            dec: None,
            resamp: None,
            tempo: 1.0,
            pitch: 0.0,
            stretch: None,
            pitch_rs: None,
            speed_rate: 0,
            speed_built: 1.0,
            own_resampler: false,
            hold: VecDeque::new(),
            dec_index: 0,
            index: 0,
            pushed: 0,
            next: VecDeque::new(),
        }
    }

    fn refresh_cur_gain(&mut self) {
        if let Some(d) = &mut self.dec
            && let Some(p) = self.queue.get(self.dec_index)
        {
            // the song's volume note may have changed since it opened (the decoder may already be on the next song)
            d.gain_note = crate::decode::GAIN_NOTES.lock().unwrap().get(p).copied().unwrap_or_default();
            let speed = d.gain_note.speed;
            if self.dec_index == self.index && self.sh.status.lock().unwrap().song_speed != speed {
                // what was heard so far was at the old speed: count on from here
                let at = snapshot(&self.sh).pos_ms;
                *self.sh.heard_at.lock().unwrap() = None;
                let mut s = self.sh.status.lock().unwrap();
                if self.state != State::Stopped {
                    (s.base_ms, s.start) = (at, heard(&self.sh));
                }
                s.song_speed = speed;
            }
        }
        if let Some(d) = &self.dec {
            self.cur_gain = compute_gain(d, self.rg_mode, self.album_gain, self.prevent_clipping, self.preamp_db, self.untagged_db);
        } else {
            self.cur_gain = 10f32.powf(self.preamp_db.clamp(-18.0, 12.0) / 20.0);
        }
    }

    fn sync_settings_status(&self) {
        let mut s = self.sh.status.lock().unwrap();
        s.queue_len = self.queue.len();
        s.queue_seq = self.queue_seq;
        s.index = self.index;
        s.repeat = self.repeat;
        s.replay_gain = self.rg_mode != ReplayGainMode::Off;
        s.rg_mode = self.rg_mode;
        s.prevent_clipping = self.prevent_clipping;
        s.preamp_db = self.preamp_db;
        s.tempo = self.tempo;
        s.pitch = self.pitch;
        s.untagged_db = self.untagged_db;
        s.gap_ms = self.gap_ms;
        s.has_previous = self.previous.is_some();
        s.repeat_left = self.repeat_left;
        s.stop_after_songs = self.stop_after_songs;
        s.ab_loop = self.ab.as_ref().map(|a| (a.1, a.2));
        s.gapless = self.gapless;
        s.skip_silence = self.skip_silence;
        s.stop_after_current = self.stop_after_current;
        s.smooth_fade = self.smooth_fade;
        s.crossfade_ms = self.crossfade_ms;
        s.album_gain = self.album_gain;
        s.applied_gain_db = if self.cur_gain > 0.0 { 20.0 * self.cur_gain.log10() } else { 0.0 };
        s.seq += 1;
        self.sh.cv.notify_all();
    }

    /// Keeps the queue about to be replaced, so RestorePrevious can bring it back.
    fn remember_queue(&mut self) {
        if !self.queue.is_empty() {
            let pos = snapshot(&self.sh).pos_ms;
            self.previous = Some((self.queue.clone(), self.index, pos, self.album_gain));
        }
    }

    fn sync_queue_mirror(&mut self) {
        if !matches!(self.play_next_at, Some((i, p)) if i == self.index && p <= self.queue.len()) {
            self.play_next_at = None;
        }
        self.queue_seq = self.queue_seq.wrapping_add(1);
        *self.sh.queue_mirror.lock().unwrap() = self.queue.clone();
        self.sync_settings_status();
    }

    fn emit_outcome(&self, manual_skip: bool) {
        self.sh.outcomes.lock().unwrap().extend(self.outcome(manual_skip));
    }

    fn outcome(&self, manual_skip: bool) -> Option<TrackOutcome> {
        let cur = snapshot(&self.sh);
        (self.state != State::Stopped && !cur.path.is_empty() && cur.pos_ms > 0)
            .then_some(TrackOutcome { path: cur.path, played_ms: cur.pos_ms, dur_ms: cur.dur_ms, manual_skip })
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            let c = if self.state == State::Playing {
                // top the buffer (and any active crossfade lookahead window) up as fast as it drains; once full, wait
                let wait = if self.dec.is_some() && (self.buffered() < self.ahead() || self.hold.len() < self.xfade_samples()) {
                    Duration::ZERO
                } else {
                    self.idle_wait()
                };
                let wait = self.check_ab().map_or(wait, |until_b| wait.min(until_b));
                match rx.recv_timeout(wait) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match rx.recv() {
                    Ok(c) => Some(c),
                    Err(_) => return,
                }
            };
            if let Some(c) = c {
                self.handle(c);
            }
            if self.state == State::Playing {
                self.pump();
                self.log_level();
            }
        }
    }

    /// How long to sleep with the buffer full. Offloaded, longer (the CPU's sleep is the point of it), but up for the
    /// moment the next song starts.
    fn idle_wait(&self) -> Duration {
        let rate = self.out.as_ref().map_or(48_000, |o| o.rate.max(1) as u64);
        // where the next song starts, or with nothing left to decode, where the sound ends
        let next = self.next.front().map(|t| t.start).or(self.dec.is_none().then_some(self.pushed));
        let to_next = next.map_or(u64::MAX, |at| at.saturating_sub(heard(&self.sh)).saturating_mul(1000) / rate);
        Duration::from_millis(to_next.saturating_add(10).min(500))
    }

    fn log_level(&mut self) {
        let (start, rate, idx) = {
            let s = self.sh.status.lock().unwrap();
            (s.start, s.rate as u64, s.index)
        };
        if self.level_logged != Some((idx, start)) && rate > 0 && self.sh.played.load(Relaxed).saturating_sub(start) > 3 * rate {
            self.level_logged = Some((idx, start));
            let meter = self.sh.bars_bits.iter().map(|b| f32::from_bits(b.load(Relaxed))).fold(0.0, f32::max);
            // the true output peak (after gain, EQ, limiter, balance) since the last log: 1.0 would be clipping
            let peak = f32::from_bits(self.sh.out_peak.swap(0, Relaxed));
            log(&format!("level 3 s in: meter {meter:.3}, output peak {peak:.3}, track gain {:.2}", self.cur_gain));
        }
        let now = (self.sh.dry.load(Relaxed), self.sh.contended.load(Relaxed), self.out.as_ref().map_or(0, |o| o.xruns()));
        // contention alone isn't a gap (it ran ~4 a minute with no xruns on the Pixel); log only audio that was lost
        if (now.0, now.2) != (self.glitches.0, self.glitches.2) {
            let ms = self.buffered() as u64 * 1000 / (rate.max(1) * self.out.as_ref().map_or(2, |o| o.ch) as u64);
            log(&format!("stutter clues: buffer ran dry {}, lock contended {}, output xruns {} (now {ms} ms buffered)", now.0, now.1, now.2));
        }
        self.glitches = now;
    }

    fn buffered(&self) -> usize {
        self.sh.buf.lock().unwrap().len()
    }

    /// About a second of audio, in samples; offloaded, a second more than the output itself holds, since it
    /// asks for all of that at once.
    fn ahead(&self) -> usize {
        self.out.as_ref().map_or(0, |o| (o.rate as usize + o.holds as usize) * o.ch)
    }

    /// Number of stereo `f32` samples held in lookahead for cross-track crossfade (`0` when crossfade is Off).
    fn xfade_samples(&self) -> usize {
        if self.crossfade_ms == 0 || self.surround_now() {
            0
        } else {
            // at most half of a short song: one shorter than the crossfade was faded out from its first second
            let most = self.dec.as_ref().and_then(|d| d.frames.map(|f| f * 500 / d.rate.max(1) as u64)).unwrap_or(u64::MAX);
            self.out.as_ref().map_or(0, |o| ((o.rate as u64 * most.min(self.crossfade_ms as u64)) / 1000) as usize * 2)
        }
    }

    fn handle(&mut self, c: Cmd) {
        if matches!(c, Cmd::Queue(..) | Cmd::QueueMode { .. } | Cmd::JumpTo(_) | Cmd::Next | Cmd::Prev | Cmd::Stop | Cmd::RestorePrevious) {
            self.repeat_left = 0; // a skip or a new queue ends "repeat this song N times"
        }
        if matches!(c, Cmd::Queue(..) | Cmd::QueueMode { .. } | Cmd::JumpTo(_) | Cmd::Next | Cmd::Prev | Cmd::Play | Cmd::RestorePrevious) {
            // an old error says nothing about this try: the Android service took it for one and let go of the audio focus
            self.sh.status.lock().unwrap().error.clear();
        }
        match c {
            Cmd::Queue(q, i) => {
                self.emit_outcome(true);
                self.remember_queue();
                self.queue = q;
                self.play_next_at = None;
                self.album_gain = false;
                self.sync_queue_mirror();
                self.start(i);
            }
            Cmd::QueueMode { paths, index, album } => {
                self.emit_outcome(true);
                self.remember_queue();
                let tail = self.take_tail(if self.smooth_fade { FADE_MS } else { 0 });
                self.queue = paths;
                self.play_next_at = None;
                self.album_gain = album;
                self.sync_queue_mirror();
                self.start_with(index, tail);
            }
            Cmd::RepeatTimes(n) => {
                // shortcut: asked in the last second or so, the gapless chain has already queued the next song, so the
                // repeats start after it; re-chaining would need the buffered audio unpicked
                self.repeat_left = n;
                self.sync_settings_status();
            }
            Cmd::SetMarks { path, start, end } => {
                self.marks = (start > 0 || end > 0).then_some((path, start, if end > start { end } else { 0 }));
            }
            Cmd::SetAbLoop(ab) => {
                let path = snapshot(&self.sh).path;
                self.ab = ab.filter(|(a, b)| b > a && !path.is_empty()).map(|(a, b)| (path, a, b));
                self.sync_settings_status();
            }
            Cmd::RestorePrevious => {
                if let Some((paths, index, pos, album)) = self.previous.take() {
                    self.emit_outcome(true);
                    self.remember_queue();
                    self.queue = paths;
                    self.play_next_at = None;
                    self.album_gain = album;
                    self.sync_queue_mirror();
                    let i = index.min(self.queue.len().saturating_sub(1));
                    self.start(i);
                    if pos > 0 && self.state != State::Stopped && self.index == i {
                        self.seek(pos);
                    }
                }
            }
            Cmd::JumpTo(i) => {
                if i < self.queue.len() {
                    self.emit_outcome(true);
                    self.skip_to(i);
                }
            }
            Cmd::RemoveAt(i) => {
                if i < self.queue.len() {
                    if i <= self.dec_index && self.state != State::Stopped {
                        self.unchain();
                    }
                    self.queue.remove(i);
                    self.play_next_at = None;
                    if self.queue.is_empty() {
                        self.sync_queue_mirror();
                        self.stop(String::new());
                    } else if i < self.index {
                        self.index -= 1;
                        self.dec_index = self.dec_index.saturating_sub(1);
                        self.sync_queue_mirror();
                    } else if i == self.index {
                        self.sync_queue_mirror();
                        let wrap = i >= self.queue.len() && self.repeat == Repeat::All;
                        if self.state == State::Playing {
                            // the song after it; past the end that stops the queue (it replayed the one before)
                            self.start(if wrap { 0 } else { i });
                        } else {
                            // stopped or paused: stay quiet, with the song after it (or the last) up from its start
                            self.index = if wrap { 0 } else { i.min(self.queue.len() - 1) };
                            self.dec_index = self.index;
                            self.stop_at_end(String::new());
                        }
                    } else {
                        self.sync_queue_mirror();
                    }
                }
            }
            Cmd::Move { from, to } => {
                if from < self.queue.len() && to < self.queue.len() && from != to {
                    let p = self.queue.remove(from);
                    self.queue.insert(to, p);
                    let shift = |i: usize| {
                        if i == from {
                            to
                        } else if from < i && i <= to {
                            i - 1
                        } else if to <= i && i < from {
                            i + 1
                        } else {
                            i
                        }
                    };
                    self.index = shift(self.index);
                    self.dec_index = shift(self.dec_index);
                    self.next.iter_mut().for_each(|t| t.index = shift(t.index));
                    self.play_next_at = None;
                    self.sync_queue_mirror();
                }
            }
            Cmd::Enqueue { path, play_next } => {
                if (play_next || self.queue.contains(&path)) && self.state != State::Stopped {
                    self.unchain();
                }
                // no duplicates: a song already queued moves instead; the playing one stays put
                if let Some(j) = self.queue.iter().position(|q| *q == path) {
                    // (stopped, too: Play goes on with it where it was left)
                    if j == self.index {
                        return;
                    }
                    self.queue.remove(j);
                    if j < self.index {
                        self.index -= 1;
                        self.dec_index = self.dec_index.saturating_sub(1);
                    }
                    if let Some((at, p)) = self.play_next_at {
                        self.play_next_at = (at == self.index && j >= self.index).then_some((at, if j < p { p - 1 } else { p }));
                    }
                }
                let was_empty = self.queue.is_empty();
                if play_next && !was_empty {
                    let pos = match self.play_next_at {
                        Some((at, p)) if at == self.index => p,
                        _ => self.index + 1,
                    }
                    .min(self.queue.len());
                    self.queue.insert(pos, path);
                    self.play_next_at = Some((self.index, pos + 1));
                } else {
                    self.queue.push(path);
                }
                self.sync_queue_mirror();
                if was_empty {
                    self.start(0);
                }
            }
            Cmd::Reshuffle => {
                if !self.queue.is_empty() {
                    if self.queue.len() > 1 {
                        if self.state != State::Stopped && self.index < self.queue.len() {
                            self.unchain();
                            self.queue.swap(0, self.index);
                            crate::shuffle(&mut self.queue[1..]);
                            self.index = 0;
                            self.dec_index = 0;
                        } else {
                            crate::shuffle(&mut self.queue);
                            self.index = 0;
                            self.dec_index = 0;
                        }
                    }
                    self.sync_queue_mirror();
                    if self.state == State::Stopped {
                        self.start(0);
                    }
                }
            }
            Cmd::SetRepeat(r) => {
                self.repeat = r;
                if self.state != State::Stopped {
                    self.unchain(); // "repeat one" in the last second repeats this song, not the next one
                }
                self.sync_settings_status();
            }
            Cmd::SetReplayGain(on) => {
                self.rg_mode = if on { ReplayGainMode::Auto } else { ReplayGainMode::Off };
                self.refresh_cur_gain();
                self.sync_settings_status();
            }
            Cmd::SetReplayGainMode(m) => {
                self.rg_mode = m;
                self.refresh_cur_gain();
                self.sync_settings_status();
            }
            Cmd::SetPreventClipping(on) => {
                self.prevent_clipping = on;
                self.refresh_cur_gain();
                self.sync_settings_status();
            }
            Cmd::SetGapMs(ms) => {
                self.gap_ms = ms.min(10_000);
                self.sync_settings_status();
            }
            Cmd::SetUntaggedDb(db) => {
                self.untagged_db = db.clamp(-12.0, 6.0);
                self.refresh_cur_gain();
                self.sync_settings_status();
            }
            Cmd::SetPreampDb(db) => {
                self.preamp_db = db.clamp(-12.0, 6.0);
                self.refresh_cur_gain();
                self.sync_settings_status();
            }
            Cmd::StopAfterSongs(n) => {
                self.stop_after_current = n == 1;
                self.stop_after_songs = n.saturating_sub(1);
                if n == 1 && self.state != State::Stopped {
                    self.unchain();
                }
                self.sync_settings_status();
            }
            Cmd::StopAfterCurrent(on) => {
                self.stop_after_current = on;
                self.stop_after_songs = 0;
                if on && self.state != State::Stopped {
                    self.unchain();
                }
                self.sync_settings_status();
            }
            Cmd::SetSkipSilence(on) => {
                self.skip_silence = on;
                self.sync_settings_status();
            }
            Cmd::SetGapless(on) => {
                self.gapless = on;
                if !on && self.state != State::Stopped {
                    self.unchain();
                }
                self.sync_settings_status();
            }
            Cmd::SetSmoothFade(on) => {
                self.smooth_fade = on;
                self.sync_settings_status();
            }
            Cmd::SetSpeed { tempo, pitch } => {
                let pos = snapshot(&self.sh).pos_ms;
                self.tempo = tempo.clamp(0.5, 2.0);
                self.pitch = pitch.clamp(-12.0, 12.0);
                self.sync_settings_status();
                // re-cut the buffered audio at the new speed, from where we are
                if self.state != State::Stopped && !self.queue.is_empty() {
                    self.seek(pos);
                }
            }
            Cmd::SetOwnResampler(on) => self.own_resampler = on, // from the next song on
            Cmd::SetPauseFadeMs(ms) => self.pause_fade_ms = ms.clamp(50, 1000), // the output buffer holds ~1 s ahead
            Cmd::SetCrossfadeMs(ms) => {
                self.crossfade_ms = if ms < 500 { 0 } else { ms.min(12_000) };
                self.sync_settings_status();
            }
            Cmd::RestoreSession { paths, index, pos_ms } => {
                // the startup restore arrives late: never replace a queue the user (or a voice search) already started
                if !paths.is_empty() && self.queue.is_empty() {
                    self.queue = paths;
                    self.album_gain = false;
                    let idx = index.min(self.queue.len() - 1);
                    self.index = idx;
                    self.dec_index = idx;
                    self.queue_seq = self.queue_seq.wrapping_add(1);
                    *self.sh.queue_mirror.lock().unwrap() = self.queue.clone();
                    if let Ok(mut d) = Decoder::open(&self.queue[idx]) {
                        let clamped_ms = d.frames.map_or(pos_ms, |f| pos_ms.min(f * 1000 / d.rate.max(1) as u64));
                        let _ = d.seek(clamped_ms);
                        let gain = compute_gain(&d, self.rg_mode, self.album_gain, self.prevent_clipping, self.preamp_db, self.untagged_db);
                        let t = Track::new(idx, &self.queue[idx], &d, self.pushed, clamped_ms, gain);
                        self.cur_gain = t.gain_lin;
                        self.dec = Some(d);
                        self.state = State::Stopped;
                        let mut s = self.sh.status.lock().unwrap();
                        s.index = idx;
                        s.queue_len = self.queue.len();
                        s.queue_seq = self.queue_seq;
                        s.path = t.path;
                        s.tags = t.tags;
                        s.dur_ms = t.dur_ms;
                        s.base_ms = clamped_ms;
                        s.pos_ms = clamped_ms;
                        s.state = State::Stopped;
                        s.seq += 1;
                        self.sh.cv.notify_all();
                    }
                }
            }
            Cmd::Play => match self.state {
                State::Paused => {
                    let resume_at = self.resume_at.take();
                    if let Some(ms) = resume_at {
                        self.seek(ms);
                        if self.state == State::Stopped {
                            return; // no output to be had
                        }
                    }
                    if self.smooth_fade && resume_at.is_some() {
                        // the same length as the pause fade-out, at least ~16 ms
                        let rate = self.out.as_ref().map_or(48_000, |o| o.rate) as usize;
                        let frames = (rate * self.pause_fade_ms as usize / 1000).max(rate / 60);
                        self.fade_in_total = frames.max(64);
                        self.fade_in_rem = self.fade_in_total;
                    }
                    // a fresh offloaded output starts from pump once it's full
                    if let Some(o) = self.out.as_ref().filter(|o| !o.waiting.get()) {
                        let _ = o.play();
                    }
                    self.set_state(State::Playing);
                }
                State::Stopped if !self.queue.is_empty() => {
                    let resume_ms = self.sh.status.lock().unwrap().base_ms;
                    self.unfinished = None; // it goes on: counted when it ends
                    let i = self.index;
                    self.start(i);
                    // not in the song after it, if this one won't open any more
                    if resume_ms > 0 && self.index == i {
                        self.seek(resume_ms);
                    }
                }
                _ => {}
            },
            Cmd::Pause => self.pause(),
            Cmd::Stop => {
                if self.state != State::Stopped {
                    self.unfinished = self.outcome(false);
                }
                if self.smooth_fade {
                    self.fade_out(self.pause_fade_ms);
                }
                self.stop(String::new());
            }
            Cmd::Next => {
                self.emit_outcome(true);
                let next_i = if self.index + 1 >= self.queue.len() && self.repeat == Repeat::All && !self.queue.is_empty() {
                    0
                } else {
                    self.index + 1
                };
                self.skip_to(next_i);
            }
            Cmd::Prev => {
                if snapshot(&self.sh).pos_ms > 3000 {
                    self.seek(0);
                } else {
                    self.emit_outcome(true);
                    let prev_i = if self.index == 0 && self.repeat == Repeat::All && !self.queue.is_empty() {
                        self.queue.len() - 1
                    } else {
                        self.index.saturating_sub(1)
                    };
                    self.skip_to(prev_i);
                }
            }
            Cmd::Seek(ms) => self.seek(ms),
        }
    }

    fn next_auto_index(&self, after: usize) -> Option<usize> {
        if self.queue.is_empty() || self.stop_after_current {
            return None;
        }
        if self.repeat_left > 0 {
            return Some(after.min(self.queue.len() - 1));
        }
        match self.repeat {
            Repeat::One => Some(after.min(self.queue.len() - 1)),
            Repeat::All => Some((after + 1) % self.queue.len()),
            Repeat::Off => (after + 1 < self.queue.len()).then_some(after + 1),
        }
    }

    /// A new song started on its own: the song-count sleep timer counts it, and stops after the last one.
    fn song_started(&mut self) {
        if self.stop_after_songs > 0 {
            self.stop_after_songs -= 1;
            self.stop_after_current = self.stop_after_songs == 0;
            self.sync_settings_status();
        }
    }

    /// The engine committed to `i` as the next song: if that's a "repeat N times" replay, one is used up.
    fn used_repeat(&mut self, i: usize) {
        if self.repeat_left > 0 && i == self.dec_index {
            self.repeat_left -= 1;
            self.sync_settings_status();
        }
    }

    /// Loops A–B: seeks back to A once playback reaches B. Returns how long until B, for the loop's wait.
    fn check_ab(&mut self) -> Option<Duration> {
        let until_end = self.check_end_mark();
        let Some((path, a, b)) = self.ab.clone() else { return until_end };
        let s = snapshot(&self.sh);
        if s.path != path {
            self.ab = None; // another song now: the loop was for the last one
            self.sync_settings_status();
            return None;
        }
        if s.state != State::Playing {
            return None;
        }
        if s.pos_ms + 5 >= b {
            self.seek(a);
            return Some(Duration::from_millis(b - a));
        }
        Some(Duration::from_millis(b - s.pos_ms))
    }

    /// Takes a just opened song to its start marker, if it's the one that has just played (repeat): the app only sends a
    /// song's markers when another song comes on. Returns where it starts, ms.
    fn to_start_mark(&self, p: &std::path::Path, d: &mut Decoder) -> u64 {
        let Some((path, start, _)) = self.marks.as_ref().filter(|m| m.1 > 0) else { return 0 };
        let past_the_end = d.frames.is_some_and(|f| *start >= f * 1000 / d.rate.max(1) as u64);
        if p.to_string_lossy() == *path && !past_the_end && d.seek(*start).is_ok() { *start } else { 0 }
    }

    /// A song with an end marker moves on there, counted as played. Returns how long until the marker.
    fn check_end_mark(&mut self) -> Option<Duration> {
        let (path, _, at) = self.marks.as_ref()?;
        let (s, at) = (snapshot(&self.sh), *at);
        if s.path != *path {
            self.marks = None;
            return None;
        }
        if at == 0 || s.state != State::Playing || self.ab.is_some() {
            return None; // an A–B loop inside the song wins
        }
        if s.pos_ms + 5 < at {
            return Some(Duration::from_millis(at - s.pos_ms));
        }
        self.emit_outcome(false);
        match self.next_auto_index(self.index) {
            Some(n) => {
                self.used_repeat(n);
                self.skip_to(n);
                self.song_started();
            }
            None => self.queue_over(),
        }
        None
    }

    /// In the last second or so of a song the next one is already decoding (gapless or crossfade), with its
    /// index fixed. Before a queue change that could move it, this drops that and reopens the current song where
    /// it is, so the change takes effect; without it, the next song played under this one's title, or twice.
    fn unchain(&mut self) {
        self.catch_up();
        if !self.next.is_empty() || self.dec_index != self.index {
            let at = snapshot(&self.sh).pos_ms;
            self.next.clear();
            self.seek(at);
        }
    }

    /// The last song has ended: stops, and says so (the app may go on with a mix), unless the sleep timer asked for it.
    fn queue_over(&mut self) {
        let ran_out = !self.stop_after_current;
        self.stop_at_end(String::new());
        if ran_out {
            self.queue_ended();
        }
    }

    fn queue_ended(&self) {
        let mut s = self.sh.status.lock().unwrap();
        s.queue_ended += 1;
        s.seq += 1;
        self.sh.cv.notify_all();
    }

    /// Stops after the last song played to its end: Play starts it again from the top, not at its end.
    fn stop_at_end(&mut self, err: String) {
        self.stop(err);
        let mut s = self.sh.status.lock().unwrap();
        (s.base_ms, s.pos_ms) = (0, 0);
    }

    /// Plays queue entry `i`, skipping forward past files that will not open; stops past the end.
    fn start(&mut self, i: usize) {
        self.start_with(i, Vec::new());
    }

    /// A skip the user asked for: the audio not yet heard blends into the new track (crossfade length, at most
    /// 2 s, or a short anti-click blend when crossfade is off).
    fn skip_to(&mut self, i: usize) {
        let ms = if self.crossfade_ms > 0 { self.crossfade_ms.min(2000) } else if self.smooth_fade { FADE_MS } else { 0 };
        let tail = self.take_tail(ms);
        self.start_with(i, tail);
    }

    /// Takes up to `ms` of what is about to be heard out of the output buffer (then the crossfade lookahead) and
    /// drops the rest; the caller blends it into a new track or plays it back faded.
    fn take_tail(&mut self, ms: u32) -> Vec<f32> {
        let Some((rate, ch)) = self.out.as_ref().map(|o| (o.rate, o.ch)) else { return Vec::new() };
        if ms == 0 || self.state != State::Playing {
            return Vec::new();
        }
        let want = rate as usize * ms as usize / 1000 * ch;
        let mut tail: Vec<f32> = {
            let mut b = self.sh.buf.lock().unwrap();
            let n = want.min(b.len()) / ch * ch;
            let t = b.drain(..n).collect();
            b.clear();
            self.pushed = self.sh.played.load(Relaxed);
            t
        };
        let more = (want - tail.len()).min(self.hold.len()) / ch * ch;
        tail.extend(self.hold.drain(..more));
        self.hold.clear();
        tail
    }

    /// Fades out the next `ms` of audio, drops what follows and waits for the fade to play: no click on pause/stop.
    fn fade_out(&mut self, ms: u32) -> bool {
        let Some((rate, ch)) = self.out.as_ref().map(|o| (o.rate, o.ch)) else { return false };
        let mut tail = self.take_tail(ms);
        let frames = tail.len() / ch;
        if frames == 0 {
            return false;
        }
        for (k, f) in tail.chunks_exact_mut(ch).enumerate() {
            let w = 1.0 - (k as f32 + 0.5) / frames as f32;
            f.iter_mut().for_each(|s| *s *= w);
        }
        self.pushed += frames as u64;
        self.sh.buf.lock().unwrap().extend(tail);
        std::thread::sleep(Duration::from_millis(frames as u64 * 1000 / rate as u64 + 40));
        true
    }

    fn start_with(&mut self, mut i: usize, mut tail: Vec<f32>) {
        self.sh.outcomes.lock().unwrap().extend(self.unfinished.take());
        self.resume_at = None;
        (self.stretch, self.pitch_rs) = (None, None);
        self.dec = None;
        self.resamp = None;
        self.hold.clear();
        self.next.clear();
        let mut err = String::new();
        let mut failed = 0;
        let d = loop {
            if i >= self.queue.len() && self.repeat == Repeat::All && failed < self.queue.len() {
                i = 0; // the last songs won't open: round again
            }
            let Some(p) = self.queue.get(i).filter(|_| failed < self.queue.len()) else {
                self.index = self.queue.len().saturating_sub(1).min(i);
                return self.stop_at_end(err);
            };
            match Decoder::open(p) {
                Ok(d) => break d,
                Err(e) => {
                    log(&e);
                    err = e;
                    i += 1;
                    failed += 1;
                }
            }
        };
        let mut d = d;
        let at_ms = self.to_start_mark(&self.queue[i], &mut d);
        let want_ch = self.surround_ch(&d);
        d.native = want_ch > 2;
        if want_ch > 2 || self.surround_now() {
            tail.clear(); // crossfades are stereo
        }
        // in-app resampling keeps the stream at the rate it has (48 kHz to start); otherwise the track's own rate
        // (surround songs always play at their own: the resampler is stereo)
        let want = if self.own_resampler && want_ch == 2 { self.out.as_ref().map_or(48_000, |o| o.rate) } else { d.rate };
        self.resamp = (want != d.rate).then(|| StereoResampler::new(d.rate, want));
        if self.out.as_ref().is_none_or(|o| o.rate != want || o.ch != want_ch) {
            tail.clear(); // a new stream at another rate: the old tail would play at the wrong speed
            self.out = None;
            log(&format!("output at {want} Hz, {want_ch} channels"));
            match open_out(&self.sh, want, want_ch) {
                Ok(o) => self.out = Some(o),
                Err(e) => return self.stop(e),
            }
        } else if let Some(o) = &self.out {
            if o.holds > 0 {
                // what the output holds is the old song: a fresh output drops it (the blend would be seconds ahead)
                tail.clear();
                self.restart_out();
                if self.out.is_none() {
                    return; // and stopped, with the reason
                }
            } else {
                let _ = o.play();
            }
        }
        {
            let mut b = self.sh.buf.lock().unwrap();
            b.clear();
            self.pushed = self.sh.played.load(Relaxed);
        }
        if self.smooth_fade {
            let frames = (d.rate as usize) / 60; // ~16 ms anti-click micro-fade on track start
            self.fade_in_total = frames.max(64);
            self.fade_in_rem = self.fade_in_total;
        } else {
            self.fade_in_rem = 0;
        }
        let gain = compute_gain(&d, self.rg_mode, self.album_gain, self.prevent_clipping, self.preamp_db, self.untagged_db);
        let t = Track::new(i, &self.queue[i], &d, self.pushed, at_ms, gain);
        self.cur_gain = t.gain_lin;
        (self.index, self.dec_index, self.dec, self.state) = (i, i, Some(d), State::Playing);
        (self.lead_trim, self.quiet) = (true, Vec::new());
        if !tail.is_empty() {
            self.fade_in_rem = 0; // the blend is the fade-in
            let mut incoming = Vec::with_capacity(tail.len());
            while incoming.len() < tail.len() {
                let Some(pcm) = self.decode_next_scaled() else { break };
                self.silent_songs = 0;
                incoming.extend(pcm);
            }
            let left = mix_crossfade_tail(&mut tail, &incoming).to_vec();
            self.pushed += ((tail.len() + left.len()) / 2) as u64;
            let mut b = self.sh.buf.lock().unwrap();
            b.extend(tail);
            b.extend(left);
        }
        self.publish(t, err);
    }

    /// Brings the position up to what the output has played, and past a gapless boundary the song too.
    fn catch_up(&mut self) {
        if let Some(o) = &self.out {
            self.sh.unheard.store(o.unheard(self.sh.sound_end.load(Relaxed)), Relaxed);
            *self.sh.heard_at.lock().unwrap() =
                (o.holds > 0 && !o.waiting.get() && self.state == State::Playing).then(|| (heard(&self.sh), Instant::now()));
        }
        let played = heard(&self.sh);
        while self.next.front().is_some_and(|t| t.start <= played) {
            self.emit_outcome(false);
            let t = self.next.pop_front().unwrap();
            self.index = t.index;
            self.publish(t, String::new());
            self.song_started();
        }
    }

    fn pump(&mut self) {
        if self.sh.lost.swap(false, Relaxed)
            && let Some((rate, ch)) = self.out.as_ref().map(|o| (o.rate, o.ch))
        {
            // the route changed (Android Auto, Bluetooth, headphones): a new stream on whatever is now the default
            log("output lost; reopening");
            if self.out.as_ref().is_some_and(|o| o.holds > 0) {
                // it goes with seconds of audio in it: decode those again, from what was last heard
                self.catch_up();
                self.out = None; // also one that waits to start, which a seek would keep
                self.seek(snapshot(&self.sh).pos_ms);
                if self.state == State::Stopped {
                    return;
                }
            } else {
                self.out = None;
                match open_out(&self.sh, rate, ch) {
                    Ok(o) => self.out = Some(o),
                    Err(e) => return self.stop(e),
                }
            }
        }
        self.catch_up();
        // an offloaded output asks for all it holds at its first call: start it once that much is decoded
        if let Some(o) = self.out.as_ref().filter(|o| o.waiting.get())
            && (self.buffered() >= o.holds as usize * o.ch || self.dec.is_none())
        {
            o.waiting.set(false);
            let _ = o.play();
        }
        let (mut buffered, ahead) = (self.buffered(), self.ahead());
        let xfade_cap = self.xfade_samples();

        // Drain any lookahead frames older than the crossfade tail window into the live output buffer.
        if self.hold.len() > xfade_cap && buffered < ahead {
            let release = ((self.hold.len() - xfade_cap).min(ahead - buffered)) & !1;
            if release > 0 {
                move_samples(&mut self.hold, &mut self.sh.buf.lock().unwrap(), release);
                self.pushed += (release / 2) as u64;
                buffered += release;
            }
        }

        if self.dec.is_some() {
            if buffered >= ahead && self.hold.len() >= xfade_cap {
                return;
            }
            match self.decode_audible() {
                Some(pcm) => {
                    if !pcm.is_empty() {
                        self.silent_songs = 0;
                    }
                    if xfade_cap == 0 {
                        self.pushed += (pcm.len() / self.out.as_ref().map_or(2, |o| o.ch)) as u64;
                        self.sh.buf.lock().unwrap().extend(pcm);
                    } else {
                        self.hold.extend(pcm);
                        if self.hold.len() > xfade_cap && buffered < ahead {
                            let release = ((self.hold.len() - xfade_cap).min(ahead - buffered)) & !1;
                            if release > 0 {
                                move_samples(&mut self.hold, &mut self.sh.buf.lock().unwrap(), release);
                                self.pushed += (release / 2) as u64;
                            }
                        }
                    }
                }
                None => {
                    self.dec = None;
                    self.resamp = None;
                    self.silent_songs += 1;
                    // on repeat, a queue with no audio in it would go round without end
                    if self.silent_songs > self.queue.len() {
                        return self.stop_at_end("there is no sound in these songs".into());
                    }
                    // smart fade: one album folder plays gaplessly, crossfade only between albums
                    let same_album = self
                        .next_auto_index(self.dec_index)
                        .and_then(|n| self.queue.get(n))
                        .zip(self.queue.get(self.dec_index))
                        .is_some_and(|(a, b)| a.parent() == b.parent());
                    if xfade_cap > 0 && !self.hold.is_empty() && !same_album {
                        self.crossfade_into_next();
                    } else {
                        if !self.hold.is_empty() {
                            let n = self.hold.len() & !1;
                            move_samples(&mut self.hold, &mut self.sh.buf.lock().unwrap(), n);
                            self.pushed += (n / 2) as u64;
                            self.hold.clear();
                        }
                        if self.gap_ms > 0 && self.next_auto_index(self.dec_index).is_some() {
                            let n = self.out.as_ref().map_or(0, |o| o.rate as u64 * self.gap_ms as u64 / 1000);
                            let ch = self.out.as_ref().map_or(2, |o| o.ch);
                            self.sh.buf.lock().unwrap().extend(std::iter::repeat_n(0.0, n as usize * ch));
                            self.pushed += n;
                        }
                        if self.gapless {
                            self.chain();
                        }
                    }
                }
            }
        } else if !self.hold.is_empty() && buffered < ahead {
            let n = (self.hold.len().min(ahead - buffered)) & !1;
            if n > 0 {
                move_samples(&mut self.hold, &mut self.sh.buf.lock().unwrap(), n);
                self.pushed += (n / 2) as u64;
            }
        } else if buffered == 0 && self.hold.is_empty() && self.next.is_empty() && self.sh.unheard.load(Relaxed) == 0 {
            self.emit_outcome(false);
            if let Some(next_i) = self.next_auto_index(self.dec_index) {
                self.used_repeat(next_i);
                self.start(next_i);
                self.song_started();
                if self.state == State::Stopped {
                    self.queue_ended(); // the songs that were left won't open
                }
            } else {
                self.queue_over();
            }
        }
    }

    /// `decode_next_scaled`, minus the silence at a track's start and, held back until sound resumes, at its end.
    /// Silences over 10 s are meant (a hidden track) and play.
    /// shortcut: the position display counts the trimmed silence out, so it runs up to the trim ahead of the file.
    fn decode_audible(&mut self) -> Option<Vec<f32>> {
        if !self.skip_silence || self.surround_now() {
            return self.decode_next_scaled();
        }
        const QUIET: f32 = 0.001; // -60 dBFS
        let cap = self.out.as_ref().map_or(48_000, |o| o.rate as usize) * 2 * 10;
        let loud = |f: &[f32]| f[0].abs() > QUIET || f[1].abs() > QUIET;
        loop {
            let Some(mut pcm) = self.decode_next_scaled() else {
                self.quiet.clear(); // the end of the track: its trailing silence is dropped
                return None;
            };
            let Some(first) = pcm.chunks_exact(2).position(loud) else {
                self.quiet.extend(pcm);
                if self.quiet.len() > cap {
                    self.lead_trim = false;
                    return Some(std::mem::take(&mut self.quiet));
                }
                continue;
            };
            if self.lead_trim {
                self.lead_trim = false;
                self.quiet.clear();
                pcm.drain(..first * 2);
            }
            let last = pcm.chunks_exact(2).rposition(loud).unwrap_or(0);
            let held = pcm.split_off((last + 1) * 2);
            let mut out = std::mem::replace(&mut self.quiet, held);
            out.extend(pcm);
            return Some(out);
        }
    }

    /// Decodes one chunk from `self.dec`, resamples to `out.rate` if needed, and applies ReplayGain + micro-fade.
    fn decode_next_scaled(&mut self) -> Option<Vec<f32>> {
        let mut pcm = loop {
            let raw = self.dec.as_mut()?.next()?;
            if let Some(o) = self.out.as_ref().filter(|o| o.ch > 2) {
                // surround: straight through, on the output's layout (no resampler or speed: they're stereo)
                let src = self.dec.as_ref().map_or(2, |d| d.native_channels() as usize);
                break to_surround(&raw, src, o.ch);
            }
            let pcm = if let Some(rs) = &mut self.resamp { rs.process(&raw) } else { raw };
            let pcm = self.speed_stages(pcm);
            // the time-stretch gathers 40 ms before it gives anything back
            if !pcm.is_empty() {
                break pcm;
            }
        };
        let g = self.cur_gain;
        let ch = self.out.as_ref().map_or(2, |o| o.ch);
        // stereo goes on over full scale: the output's limiter brings peaks down cleanly, cutting them here distorts.
        // Surround has no limiter
        let max = if ch == 2 { f32::MAX } else { 1.0 };
        if self.fade_in_rem > 0 && self.fade_in_total > 0 {
            let total = self.fade_in_total as f32;
            for frame in pcm.chunks_exact_mut(ch) {
                let ramp = if self.fade_in_rem > 0 {
                    let step = 1.0 - (self.fade_in_rem as f32 / total);
                    self.fade_in_rem -= 1;
                    step
                } else {
                    1.0
                };
                let fg = g * ramp;
                for s in frame {
                    *s = (*s * fg).clamp(-max, max);
                }
            }
        } else if (g - 1.0).abs() > 1e-4 {
            for s in &mut pcm {
                *s = (*s * g).clamp(-max, max);
            }
        }
        Some(pcm)
    }

    /// Speed and pitch: time-stretch by tempo/pitch-ratio, then resample by the pitch ratio (shorter = higher).
    fn speed_stages(&mut self, pcm: Vec<f32>) -> Vec<f32> {
        // the decoding song's own speed, else the player's
        let tempo = self.dec.as_ref().map(|d| d.gain_note.speed).filter(|&s| s > 0.0).unwrap_or(self.tempo).clamp(0.5, 2.0);
        if tempo == 1.0 && self.pitch == 0.0 {
            return pcm;
        }
        let rate = self.out.as_ref().map_or(48_000, |o| o.rate);
        let ratio = 2f32.powf(self.pitch / 12.0);
        if self.speed_rate != rate || tempo != self.speed_built || (self.stretch.is_none() && self.pitch_rs.is_none()) {
            self.speed_built = tempo;
            let stretch = tempo / ratio;
            self.stretch = ((stretch - 1.0).abs() > 1e-3).then(|| crate::dsp::TimeStretch::new(rate, stretch));
            self.pitch_rs = (self.pitch != 0.0).then(|| StereoResampler::new((rate as f32 * ratio).round() as u32, rate));
            self.speed_rate = rate;
        }
        let pcm = if let Some(ts) = &mut self.stretch { ts.process(&pcm) } else { pcm };
        if let Some(rs) = &mut self.pitch_rs { rs.process(&pcm) } else { pcm }
    }

    /// Mixes the held outgoing tail (`self.hold`) with the opening seconds of the next playable track using an
    /// equal-power cosine curve, resampling seamlessly if sample rates differ.
    fn crossfade_into_next(&mut self) {
        let Some(mut out_rate) = self.out.as_ref().map(|o| o.rate) else {
            self.hold.clear();
            return;
        };
        // Locate the next openable track in the queue (respecting Repeat mode and skipping broken files).
        let mut probe = self.dec_index;
        let mut opened: Option<(usize, Decoder)> = None;
        for _ in 0..self.queue.len().max(1) {
            let Some(cand) = self.next_auto_index(probe) else {
                break;
            };
            let Some(p) = self.queue.get(cand) else {
                break;
            };
            match Decoder::open(p) {
                Ok(d) => {
                    self.used_repeat(cand);
                    opened = Some((cand, d));
                    break;
                }
                Err(e) => {
                    log(&e);
                    if self.repeat == Repeat::One {
                        break;
                    }
                    probe = cand;
                }
            }
        }

        let tail_len = self.hold.len() & !1;
        let mut tail: Vec<f32> = self.hold.drain(..tail_len).collect();
        self.hold.clear();

        // a surround song next: no blend (it's stereo); it starts on its own surround output after this one ends
        let opened = opened.filter(|(_, d)| self.surround_ch(d) == 2);
        let Some((next_i, mut next_d)) = opened else {
            // End of queue (`Repeat::Off`): flush the final track's natural tail untouched.
            self.pushed += (tail.len() / 2) as u64;
            self.sh.buf.lock().unwrap().extend(tail);
            return;
        };

        // bit-perfect USB and another rate: the output moves to the next song's rate now and the outgoing song's
        // fading tail is converted instead, so the next song is bit-perfect from its first sample (the blend
        // itself is mixed either way)
        if self.sh.out_fmt.load(Relaxed) != 0 && next_d.rate != out_rate {
            tail = self.switch_rate_under(tail, next_d.rate);
            out_rate = next_d.rate;
        }

        let at_ms = self.to_start_mark(&self.queue[next_i], &mut next_d);
        let next_rs = (next_d.rate != out_rate).then(|| StereoResampler::new(next_d.rate, out_rate));
        let next_gain = compute_gain(&next_d, self.rg_mode, self.album_gain, self.prevent_clipping, self.preamp_db, self.untagged_db);

        let t = Track::new(next_i, &self.queue[next_i], &next_d, self.pushed, at_ms, next_gain);
        // the next song is the one decoding from here; what the time-stretch still holds is the old one's
        (self.dec_index, self.dec, self.resamp) = (next_i, Some(next_d), next_rs);
        (self.stretch, self.pitch_rs) = (None, None);

        // a second extra: beat matching may drop up to a beat from the start
        let want = tail.len() + if BEAT_MATCH.load(Relaxed) { out_rate as usize * 2 } else { 0 };
        let mut incoming = Vec::with_capacity(want + 4096);
        while incoming.len() < want {
            let Some(raw) = self.dec.as_mut().and_then(|d| d.next()) else { break };
            let chunk = if let Some(rs) = &mut self.resamp { rs.process(&raw) } else { raw };
            let mut chunk = self.speed_stages(chunk);
            if (next_gain - 1.0).abs() > 1e-4 {
                for s in &mut chunk {
                    *s *= next_gain;
                }
            }
            incoming.extend(chunk);
        }

        // (songs from one folder never get here: they play on gaplessly)
        trim_fade_silence(&mut tail, &mut incoming);
        if BEAT_MATCH.load(Relaxed) {
            let d = crate::sonic::beat_offset(&tail, &incoming, out_rate);
            log(&format!("beat match: {}", d.map_or("tempos differ or no clear beat".into(), |d| format!("next song starts {} ms in", d as u64 * 1000 / out_rate as u64))));
            incoming.drain(..(d.unwrap_or(0) * 2).min(incoming.len()));
        }
        if !incoming.is_empty() {
            self.silent_songs = 0;
        }
        let leftover = mix_crossfade_tail(&mut tail, &incoming).to_vec();
        self.next.push_back(t);

        self.pushed += (tail.len() / 2) as u64;
        self.sh.buf.lock().unwrap().extend(tail);

        // Put any leftover decoded incoming samples right into `self.hold` for the new track's own stream!
        if !leftover.is_empty() {
            self.hold.extend(leftover);
        }
        self.cur_gain = next_gain;
        self.fade_in_rem = 0;
    }

    /// The decoder reached the end: when the following track has the same rate, decode it straight on (gapless).
    /// Otherwise leave it to `pump` once the output has drained.
    fn chain(&mut self) {
        let Some(i) = self.next_auto_index(self.dec_index) else { return };
        let Some(p) = self.queue.get(i) else { return };
        if let Ok(mut d) = Decoder::open(p)
            && let Some((out_rate, out_ch)) = self.out.as_ref().map(|o| (o.rate, o.ch))
            && self.surround_ch(&d) == out_ch
            && (out_rate == d.rate || (self.own_resampler && out_ch == 2))
        {
            d.native = out_ch > 2;
            let at_ms = self.to_start_mark(p, &mut d);
            // another rate with in-app resampling: convert it and carry on, no gap
            self.resamp = (out_rate != d.rate).then(|| StereoResampler::new(d.rate, out_rate));
            let gain = compute_gain(&d, self.rg_mode, self.album_gain, self.prevent_clipping, self.preamp_db, self.untagged_db);
            let t = Track::new(i, p, &d, self.pushed, at_ms, gain);
            self.cur_gain = t.gain_lin;
            self.next.push_back(t);
            self.used_repeat(i);
            (self.dec_index, self.dec, self.lead_trim) = (i, Some(d), true);
        }
    }

    /// A surround song is playing through all its channels.
    fn surround_now(&self) -> bool {
        self.out.as_ref().is_some_and(|o| o.ch > 2)
    }

    /// The output channels a song plays through: 6 (5.1) or 8 (7.1) for a surround song when "Surround output" is
    /// on and the output device has them, else 2.
    fn surround_ch(&self, d: &Decoder) -> usize {
        let src = d.native_channels() as usize;
        if !self.sh.surround.load(Relaxed) || src <= 2 {
            return 2;
        }
        let dev = max_out_channels();
        match (src, dev) {
            (7.., 8..) => 8,
            (_, 6..) => 6,
            _ => 2,
        }
    }

    /// Moves the output to `rate` in the middle of the outgoing song (bit-perfect crossfade): what's buffered and
    /// `tail` are converted to the new rate and returned as the tail to blend. The old output gets 20 ms faded out
    /// and the new one 20 ms faded in, so the change is a short dip rather than a click.
    fn switch_rate_under(&mut self, tail: Vec<f32>, rate: u32) -> Vec<f32> {
        let Some(old) = self.out.as_ref().map(|o| o.rate) else { return tail };
        let ramp = old as usize / 50;
        let mut rest: Vec<f32> = {
            let mut b = self.sh.buf.lock().unwrap();
            let v: Vec<f32> = b.drain(..).collect();
            self.pushed = self.sh.played.load(Relaxed);
            v
        };
        rest.extend(tail);
        let n = (ramp * 2).min(rest.len() / 2 * 2);
        let mut fade: Vec<f32> = rest.drain(..n).collect();
        for (k, f) in fade.chunks_exact_mut(2).enumerate() {
            let w = 1.0 - (k as f32 + 0.5) / (n / 2).max(1) as f32;
            f.iter_mut().for_each(|s| *s *= w);
        }
        self.pushed += (n / 2) as u64;
        self.sh.buf.lock().unwrap().extend(fade);
        // let the fade play out (plus the output's own buffer) before the old stream goes
        std::thread::sleep(Duration::from_millis((n / 2) as u64 * 1000 / old as u64 + 40));
        self.out = None;
        log(&format!("output at {rate} Hz under the crossfade"));
        self.pushed = self.sh.played.load(Relaxed);
        let was = self.sh.fmt_gen.load(Relaxed);
        {
            // the outgoing song's clock carries on from here, counted at the new rate; publishing the rate is what
            // tells the platform to put the DAC in that mode
            let pos = snapshot(&self.sh).pos_ms;
            let mut st = self.sh.status.lock().unwrap();
            (st.base_ms, st.start, st.rate) = (pos, self.pushed, rate);
            st.seq += 1;
            self.sh.cv.notify_all();
        }
        // Android: changing the DAC's mode reconnects any open stream (a second dip), so open only once it's set
        #[cfg(target_os = "android")]
        for _ in 0..60 {
            if self.sh.fmt_gen.load(Relaxed) != was {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = was;
        match open_out(&self.sh, rate, 2) {
            Ok(o) => self.out = Some(o),
            Err(e) => {
                self.stop(e);
                return Vec::new();
            }
        }
        let mut out = StereoResampler::new(old, rate).process(&rest);
        let up = (rate as usize / 50 * 2).min(out.len() / 2 * 2);
        for (k, f) in out[..up].chunks_exact_mut(2).enumerate() {
            let w = (k as f32 + 0.5) / (up / 2).max(1) as f32;
            f.iter_mut().for_each(|s| *s *= w);
        }
        out
    }

    /// A new offloaded output in place of the old, so what the old one holds (seconds of it) isn't heard.
    fn restart_out(&mut self) {
        let Some((rate, ch)) = self.out.as_ref().map(|o| (o.rate, o.ch)) else { return };
        self.out = None;
        match open_out(&self.sh, rate, ch) {
            Ok(o) => self.out = Some(o),
            Err(e) => self.stop(e),
        }
    }

    fn seek(&mut self, mut ms: u64) {
        // some formats refuse a place past the end, and the song would start over
        let dur = self.sh.status.lock().unwrap().dur_ms;
        if dur > 0 {
            ms = ms.min(dur - 1);
        }
        self.resume_at = None;
        (self.stretch, self.pitch_rs) = (None, None);
        if self.queue.is_empty() || self.index >= self.queue.len() {
            return;
        }
        // In-place fast seek when we already hold the active track's decoder (avoids reopening file or flashing 0:00).
        let can_reuse = self.dec.is_some() && self.dec_index == self.index && self.next.is_empty();
        if !can_reuse {
            let Ok(mut d) = Decoder::open(&self.queue[self.index]) else {
                return;
            };
            let ch = self.surround_ch(&d);
            d.native = ch > 2;
            if self.out.as_ref().is_none_or(|o| o.rate != d.rate || o.ch != ch)
                && self.state != State::Stopped
            {
                self.out = None;
                match open_out(&self.sh, d.rate, ch) {
                    Ok(o) => self.out = Some(o),
                    Err(e) => return self.stop(e),
                }
            }
            self.dec_index = self.index;
            self.dec = Some(d);
        } else if self.out.is_none() && self.state != State::Stopped {
            // a pause closed the offloaded output: open it again, at the rate it had
            let rate = self.sh.status.lock().unwrap().rate;
            match open_out(&self.sh, rate, 2) {
                Ok(o) => self.out = Some(o),
                Err(e) => return self.stop(e),
            }
        }
        self.next.clear();
        self.hold.clear();
        (self.lead_trim, self.quiet) = (false, Vec::new());
        // one that hasn't started yet holds nothing
        if self.dec.is_some() && self.out.as_ref().is_some_and(|o| o.holds > 0 && !o.waiting.get()) {
            self.restart_out();
        }
        if let Some(d) = &mut self.dec
            && d.seek(ms).is_ok()
        {
            self.resamp = self
                .out
                .as_ref()
                .filter(|o| o.rate != d.rate)
                .map(|o| StereoResampler::new(d.rate, o.rate));
            let played_now = {
                let mut b = self.sh.buf.lock().unwrap();
                b.clear();
                let p = self.sh.played.load(Relaxed);
                self.pushed = p;
                p
            };
            if self.smooth_fade {
                let frames = (d.rate as usize) / 80;
                self.fade_in_total = frames.max(64);
                self.fade_in_rem = self.fade_in_total;
            }
            // a fresh output that isn't offloaded runs at once
            if let Some(o) = self.out.as_ref().filter(|o| self.state == State::Paused && o.holds == 0) {
                let _ = o.pause();
            }
            let mut s = self.sh.status.lock().unwrap();
            s.start = played_now;
            // the output may have reopened at the song's own rate: the position is counted in its frames
            s.rate = self.out.as_ref().map_or(s.rate, |o| o.rate);
            s.base_ms = ms;
            s.pos_ms = ms;
            s.seq += 1;
            self.sh.cv.notify_all();
        }
    }

    fn pause(&mut self) {
        if self.state == State::Playing {
            let offloaded = self.out.as_ref().is_some_and(|o| o.holds > 0);
            let faded = self.smooth_fade && !offloaded && self.fade_out(self.pause_fade_ms);
            // the next song may have begun during the fade: the position is then in that one
            self.catch_up();
            // a paused offloaded output drops the seconds it holds (2 s of the song were skipped on the Pixel 9), so
            // Play goes back to what was heard last
            if faded || offloaded {
                self.resume_at = Some(snapshot(&self.sh).pos_ms);
            }
            if let Some(o) = &self.out {
                let _ = o.pause();
            }
            *self.sh.heard_at.lock().unwrap() = None;
            self.set_state(State::Paused);
            if offloaded {
                self.out = None; // after the state: closing takes half a second. Play opens a new one
            }
        }
    }

    /// Releases the output (nothing holds the audio device while stopped); the queue and index stay for Play.
    fn stop(&mut self, err: String) {
        log(&format!("stop {err}"));
        // Play resumes from here (Android Auto stops when the car turns off); before, it went back to the last seek
        let at = if self.state == State::Stopped { self.sh.status.lock().unwrap().base_ms } else { snapshot(&self.sh).pos_ms };
        self.resume_at = None;
        self.stop_after_current = false; // the sleep timer's "end of track" is used up
        self.stop_after_songs = 0;
        self.silent_songs = 0;
        (self.out, self.dec, self.resamp) = (None, None, None);
        self.hold.clear();
        self.next.clear();
        self.sh.buf.lock().unwrap().clear();
        for b in &self.sh.bars_bits {
            b.store(0, Relaxed);
        }
        self.state = State::Stopped;
        let mut s = self.sh.status.lock().unwrap();
        s.state = State::Stopped;
        s.stop_after_current = false;
        s.stop_after_songs = 0;
        s.index = self.index;
        s.queue_len = self.queue.len();
        (s.base_ms, s.pos_ms) = (at, at);
        if !err.is_empty() {
            s.error = err;
        }
        s.seq += 1;
        self.sh.cv.notify_all();
    }

    fn set_state(&mut self, st: State) {
        self.state = st;
        let mut s = self.sh.status.lock().unwrap();
        s.state = st;
        s.seq += 1;
        self.sh.cv.notify_all();
    }

    fn publish(&self, t: Track, err: String) {
        log(&format!("track {} {}", t.index, t.path));
        let mut s = self.sh.status.lock().unwrap();
        let gain_db = if t.gain_lin > 0.0 { 20.0 * t.gain_lin.log10() } else { 0.0 };
        (s.index, s.path, s.tags, s.dur_ms, s.start, s.base_ms, s.state) = (t.index, t.path, t.tags, t.dur_ms, t.start, t.base_ms, self.state);
        (s.src_rate, s.src_channels) = (t.src_rate, t.src_channels);
        s.queue_len = self.queue.len();
        s.queue_seq = self.queue_seq;
        s.repeat = self.repeat;
        s.replay_gain = self.rg_mode != ReplayGainMode::Off;
        s.rg_mode = self.rg_mode;
        s.prevent_clipping = self.prevent_clipping;
        s.preamp_db = self.preamp_db;
        s.song_speed = t.song_speed;
        s.tempo = self.tempo;
        s.pitch = self.pitch;
        s.untagged_db = self.untagged_db;
        s.gap_ms = self.gap_ms;
        s.has_previous = self.previous.is_some();
        s.repeat_left = self.repeat_left;
        s.stop_after_songs = self.stop_after_songs;
        s.ab_loop = self.ab.as_ref().map(|a| (a.1, a.2));
        s.gapless = self.gapless;
        s.skip_silence = self.skip_silence;
        s.stop_after_current = self.stop_after_current;
        s.smooth_fade = self.smooth_fade;
        s.crossfade_ms = self.crossfade_ms;
        s.album_gain = self.album_gain;
        s.applied_gain_db = gain_db;
        s.rate = self.out.as_ref().map_or(0, |o| o.rate);
        s.error = err;
        s.seq += 1;
        self.sh.cv.notify_all();
    }
}

/// The output stream, at the current track's rate.
struct Out {
    rate: u32,
    /// Frames the output buffers itself: 0, or seconds when offloaded.
    holds: u32,
    /// Its channel count: 2, or 6/8 for surround.
    ch: usize,
    /// Opened but not started: an offloaded output waits until there's enough to give it.
    waiting: std::cell::Cell<bool>,
    #[cfg(target_os = "android")]
    s: ndk::audio::AudioStream,
    #[cfg(not(target_os = "android"))]
    s: cpal::Stream,
}

/// The first `n` samples of `from`, onto the end of `to`: in blocks, as every sample of a crossfaded song comes by.
fn move_samples(from: &mut VecDeque<f32>, to: &mut VecDeque<f32>, n: usize) {
    let (first, rest) = from.as_slices();
    let k = n.min(first.len());
    to.extend(&first[..k]);
    to.extend(&rest[..n - k]);
    from.drain(..n);
}

/// The output's callback: hands it what is buffered, silence for the rest, and updates the 12-band level envelope.
/// Mono fold, then balance: the far side fades out linearly while the near side stays at full level.
pub fn channel_mix(o: &mut [f32], balance: f32, mono: bool) {
    if !mono && balance == 0.0 {
        return;
    }
    let (gl, gr) = (1.0 - balance.max(0.0), 1.0 + balance.min(0.0));
    for f in o.as_chunks_mut::<2>().0 {
        if mono {
            let m = (f[0] + f[1]) * 0.5;
            (f[0], f[1]) = (m, m);
        }
        f[0] *= gl;
        f[1] *= gr;
    }
}

fn fill(sh: &Shared, o: &mut [f32]) {
    let n = {
        // shortcut: a mutex in the audio callback (as in dsd-rst); swap for a lock-free ring if it ever glitches
        let mut b = sh.buf.try_lock().unwrap_or_else(|_| {
            sh.contended.fetch_add(1, Relaxed);
            sh.buf.lock().unwrap()
        });
        let n = o.len().min(b.len());
        if n > 0 && n < o.len() {
            sh.dry.fetch_add(1, Relaxed);
        }
        let (first, rest) = b.as_slices();
        let k = n.min(first.len());
        o[..k].copy_from_slice(&first[..k]);
        o[k..n].copy_from_slice(&rest[..n - k]);
        b.drain(..n);
        o[n..].fill(0.0);
        sh.played.fetch_add((n / sh.out_ch.load(Relaxed)) as u64, Relaxed);
        n
    };
    let ch = sh.out_ch.load(Relaxed);
    let given = sh.given.fetch_add((o.len() / ch) as u64, Relaxed);
    if n > 0 {
        sh.sound_end.store(given + (n / ch) as u64, Relaxed);
    }
    let stereo = ch == 2;
    // surround: EQ, balance and the spectrum bars are stereo, so only the meter
    if stereo {
        sh.dsp.lock().unwrap().process(&mut o[..n]);
        channel_mix(&mut o[..n], f32::from_bits(sh.balance_bits.load(Relaxed)), sh.mono.load(Relaxed));
    }
    sh.out_peak.fetch_max(o[..n].iter().fold(0.0f32, |m, s| m.max(s.abs())).to_bits(), Relaxed);
    if !stereo {
        return;
    }
    // Lightweight multi-band envelope estimator outside the buffer lock: splits the callback slice into 12 time/frequency
    // buckets using zero-crossing + difference-filter energy so bass/mid/treble movement feels lively with zero FFT cost.
    if n >= 24 {
        let frames = (n / 2).min(1024);
        let mut low = 0.0f32;
        let mut mid = 0.0f32;
        let mut high = 0.0f32;
        let mut lp = 0.0f32;
        let mut prev = 0.0f32;
        for f in 0..frames {
            let mono = (o[f * 2] + o[f * 2 + 1]) * 0.5;
            lp += 0.12 * (mono - lp);
            let hp = mono - prev;
            let bp = mono - lp - hp * 0.35;
            prev = mono;
            low += lp * lp;
            mid += bp * bp;
            high += hp * hp;
        }
        let inv = 1.0 / frames as f32;
        let e_low = (low * inv).sqrt() * 3.4;
        let e_mid = (mid * inv).sqrt() * 4.2;
        let e_high = (high * inv).sqrt() * 5.0;
        let chunk = (frames / 12).max(1);
        for band in 0..12 {
            let start = (band * chunk).min(frames - 1) * 2;
            let end = ((band + 1) * chunk).min(frames) * 2;
            let mut peak = 0.0f32;
            for &s in &o[start..end] {
                peak = peak.max(s.abs());
            }
            let spectral = match band {
                0..=3 => e_low * (1.1 - band as f32 * 0.06),
                4..=7 => e_mid * (0.95 + (band as f32 - 5.5).abs() * 0.05),
                _ => e_high * (0.85 + (11 - band) as f32 * 0.06),
            };
            let target = ((spectral * 0.65 + peak * 0.75).sqrt()).clamp(0.0, 1.0);
            let old = f32::from_bits(sh.bars_bits[band].load(Relaxed));
            let smoothed = if target > old { old * 0.35 + target * 0.65 } else { old * 0.80 + target * 0.20 };
            sh.bars_bits[band].store(smoothed.to_bits(), Relaxed);
        }
    }
}

/// A surround song's samples (`src` channels, WAV order) on a 5.1 or 7.1 output (`dev` = 6 or 8): the layouts
/// `downmix_to_stereo` knows placed in their slots (missing ones silent), 6.1's back centre on both backs, and 7.1
/// folded to 5.1 (sides into backs) when the output has six.
fn to_surround(x: &[f32], src: usize, dev: usize) -> Vec<f32> {
    // slot (L R C LFE BL BR SL SR) of each source channel
    let slots: &[usize] = match src {
        3 => &[0, 1, 2],
        4 => &[0, 1, 4, 5],
        5 => &[0, 1, 2, 4, 5],
        6 => &[0, 1, 2, 3, 4, 5],
        7 => &[0, 1, 2, 3, 4, 6, 7], // the back centre goes to both backs below
        _ => &[0, 1, 2, 3, 4, 5, 6, 7],
    };
    let mut out = Vec::with_capacity(x.len() / src.max(1) * dev);
    for f in x.chunks_exact(src.max(1)) {
        let mut s = [0f32; 8];
        for (&v, &slot) in f.iter().zip(slots) {
            s[slot] = v;
        }
        if src == 7 {
            s[5] = s[4];
        }
        if dev == 6 {
            const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
            if src >= 7 {
                (s[4], s[5]) = ((s[4] + s[6]) * H, (s[5] + s[7]) * H);
            }
            out.extend_from_slice(&s[..6]);
        } else {
            out.extend_from_slice(&s);
        }
    }
    out
}

/// How many channels the output device takes (desktop: the default device's widest format; Android: 2 for now).
#[cfg(not(target_os = "android"))]
fn max_out_channels() -> usize {
    use cpal::traits::{DeviceTrait, HostTrait};
    cpal::default_host()
        .default_output_device()
        .and_then(|d| d.supported_output_configs().ok())
        .map_or(2, |c| c.map(|c| c.channels() as usize).max().unwrap_or(2))
}

#[cfg(target_os = "android")]
fn max_out_channels() -> usize {
    2
}

/// AAudio directly rather than through cpal, which cannot ask for power-saving mode: that mode puts the stream on
/// the phone's deep-buffer output (90 ms buffers on the Pixel 9), so the CPU sleeps between refills.
// shortcut: Android output stays stereo (surround_ch never asks for more there); HDMI/USB multichannel is to do
#[cfg(target_os = "android")]
fn open_out(sh: &Arc<Shared>, rate: u32, _ch: usize) -> Result<Out, String> {
    sh.out_ch.store(2, Relaxed);
    {
        let mut dsp = sh.dsp.lock().unwrap();
        dsp.set_rate(rate);
    }
    use ndk::audio::*;
    let try_open = |perf: AudioPerformanceMode, start: bool| -> Result<AudioStream, String> {
        let (s, l) = (sh.clone(), sh.clone());
        let fmt = sh.out_fmt.load(Relaxed);
        // integer formats: our float, rounded (exact for 16-bit sources at unity gain); the scratch is the callback's
        let mut scratch: Vec<f32> = Vec::new();
        let st = AudioStreamBuilder::new()
            .map_err(|e| e.to_string())?
            .direction(AudioDirection::Output)
            .channel_count(2)
            .format(match fmt {
                2 => AudioFormat::PCM_I16,
                22 => AudioFormat::__Unknown(4), // AAUDIO_FORMAT_PCM_I32 (API 31), not named in ndk 0.9
                _ => AudioFormat::PCM_Float,
            })
            .sample_rate(rate as i32)
            .performance_mode(perf)
            .usage(AudioUsage::Media)
            .content_type(AudioContentType::Music)
            .data_callback(Box::new(move |_, data, frames| {
                let n = frames.max(0) as usize * 2;
                match fmt {
                    2 | 22 => {
                        scratch.resize(n, 0.0);
                        fill(&s, &mut scratch);
                        if fmt == 2 {
                            let o = unsafe { std::slice::from_raw_parts_mut(data.cast::<i16>(), n) };
                            for (o, x) in o.iter_mut().zip(&scratch) {
                                *o = (x * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                            }
                        } else {
                            let o = unsafe { std::slice::from_raw_parts_mut(data.cast::<i32>(), n) };
                            for (o, x) in o.iter_mut().zip(&scratch) {
                                *o = (*x as f64 * 2_147_483_648.0).round().clamp(-2_147_483_648.0, 2_147_483_647.0) as i32;
                            }
                        }
                    }
                    _ => fill(&s, unsafe { std::slice::from_raw_parts_mut(data.cast::<f32>(), n) }),
                }
                AudioCallbackResult::Continue
            }))
            .error_callback(Box::new(move |_, _| l.lost.store(true, Relaxed)))
            .open_stream()
            .map_err(|e| e.to_string())?;
        if start {
            st.request_start().map_err(|e| e.to_string())?;
        }
        Ok(st)
    };
    for n in [&sh.unheard, &sh.given, &sh.sound_end] {
        n.store(0, Relaxed);
    }
    *sh.heard_at.lock().unwrap() = None;
    // a fresh output has nothing to reopen for (a setting change before anything played asked for one)
    sh.lost.store(false, Relaxed);
    // AAUDIO_PERFORMANCE_MODE_POWER_SAVING_OFFLOADED (Android 16): our PCM, through the DSP's own big buffer
    const OFFLOADED: i32 = 13;
    let after_offloaded = sh.offloaded.swap(false, Relaxed);
    if sh.offload.load(Relaxed) && sh.out_fmt.load(Relaxed) == 0 {
        let mut res = try_open(AudioPerformanceMode::__Unknown(OFFLOADED), false);
        // the DSP can still be letting go of the output just closed (a skip): a moment later it takes the new one
        for wait in 1..=4 {
            let (Err(e), true) = (&res, after_offloaded) else { break };
            log(&format!("offloaded output not free yet ({e}), try {wait}"));
            std::thread::sleep(Duration::from_millis(60));
            res = try_open(AudioPerformanceMode::__Unknown(OFFLOADED), false);
        }
        match res {
            Ok(s) if s.performance_mode() == AudioPerformanceMode::__Unknown(OFFLOADED) => {
                // it offers ~24 s; 3 s still lets the CPU sleep, and keeps volume, EQ and pause quick
                let holds = s.set_buffer_size_in_frames(rate as i32 * 3).unwrap_or(rate as i32 * 3).max(0) as u32;
                log(&format!("output at {rate} Hz offloaded, holding {holds} frames"));
                sh.offloaded.store(true, Relaxed);
                return Ok(Out { rate, ch: 2, holds, waiting: std::cell::Cell::new(true), s });
            }
            Ok(_) => log("offloaded output not granted; using power saving"),
            Err(e) => log(&format!("offloaded output failed ({e}); using power saving")),
        }
    }
    let st = match try_open(AudioPerformanceMode::PowerSaving, true) {
        Ok(s) => {
            log(&format!("output at {rate} Hz, mode {:?}, burst {} frames, buffer {} frames", s.performance_mode(), s.frames_per_burst(), s.buffer_size_in_frames()));
            s
        }
        Err(e) => {
            log(&format!("AAudio PowerSaving failed at {rate} Hz ({e}); retrying standard mixer"));
            try_open(AudioPerformanceMode::None, true)?
        }
    };
    Ok(Out { rate, ch: 2, holds: 0, waiting: std::cell::Cell::new(false), s: st })
}

/// The DSP takes about 2 s to let go of an offloaded output closed while it plays, and refuses the next one until then
/// (a skip then went on without battery saver). Paused first, it lets go at once.
#[cfg(target_os = "android")]
impl Drop for Out {
    fn drop(&mut self) {
        if self.holds > 0 && !self.waiting.get() {
            let _ = self.pause();
        }
    }
}

/// CLOCK_MONOTONIC, which AAudio's timestamps are in (an `Instant` doesn't give its number out).
#[cfg(target_os = "android")]
fn monotonic_ns() -> i64 {
    unsafe extern "C" {
        fn clock_gettime(clock: i32, time: *mut [i64; 2]) -> i32; // timespec on 64-bit: seconds, nanoseconds
    }
    let mut t = [0i64; 2];
    // SAFETY: `t` is as large as the timespec it fills (this app is 64-bit only)
    unsafe { clock_gettime(1, &mut t) };
    t[0] * 1_000_000_000 + t[1]
}

#[cfg(target_os = "android")]
impl Out {
    fn play(&self) -> Result<(), ndk::audio::AudioError> {
        self.s.request_start()
    }

    /// Times the output's callback came too late and the device played a gap (counted by AAudio).
    fn xruns(&self) -> u64 {
        self.s.x_run_count().max(0) as u64
    }

    /// Frames of sound taken but not yet played, `sound_end` being where the last of it is (only offloaded outputs
    /// hold enough to matter). The silence they get after the last song doesn't count, or it would never end.
    fn unheard(&self, sound_end: u64) -> u64 {
        if self.holds == 0 { 0 } else { sound_end.saturating_sub(self.heard()) }
    }

    /// Frames that have come out of the offloaded output. `frames_read` alone gains about 0.1 s on the sound at every
    /// refill (1.7 s after half a minute on the Pixel 9: the end of the last song was cut off), so it's the hardware's
    /// last timestamp and the time since. Never past `frames_read`: just after a pause the timestamp is an old one.
    fn heard(&self) -> u64 {
        use ndk::audio::{AudioStreamState, Clockid};
        let read = self.s.frames_read().max(0);
        let Ok(t) = self.s.timestamp(Clockid::Monotonic) else { return read as u64 };
        let since = if self.s.state() == AudioStreamState::Started { (monotonic_ns() - t.time_nanoseconds).max(0) } else { 0 };
        (t.frame_position + (since as i128 * self.rate as i128 / 1_000_000_000) as i64).clamp(0, read) as u64
    }

    fn pause(&self) -> Result<(), ndk::audio::AudioError> {
        self.s.request_pause()
    }
}

#[cfg(not(target_os = "android"))]
impl Out {
    fn play(&self) -> Result<(), cpal::Error> {
        cpal::traits::StreamTrait::play(&self.s)
    }

    fn unheard(&self, _sound_end: u64) -> u64 {
        0
    }

    fn xruns(&self) -> u64 {
        0
    }


    fn pause(&self) -> Result<(), cpal::Error> {
        cpal::traits::StreamTrait::pause(&self.s)
    }
}

#[cfg(not(target_os = "android"))]
fn open_out(sh: &Arc<Shared>, rate: u32, ch: usize) -> Result<Out, String> {
    sh.dsp.lock().unwrap().set_rate(rate);
    sh.out_ch.store(ch, Relaxed);
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let d = cpal::default_host().default_output_device().ok_or("no audio output device")?;
    let cfg = cpal::StreamConfig { channels: ch as u16, sample_rate: rate, buffer_size: cpal::BufferSize::Default };
    let (s, l) = (sh.clone(), sh.clone());
    let st = d
        .build_output_stream(
            cfg,
            move |o: &mut [f32], _: &cpal::OutputCallbackInfo| fill(&s, o),
            move |e: cpal::Error| {
                // cpal reports underruns as errors; the stream carries on through those
                if e.kind() != cpal::ErrorKind::Xrun {
                    l.lost.store(true, Relaxed);
                }
            },
            None,
        )
        .map_err(|e| e.to_string())?;
    st.play().map_err(|e| e.to_string())?;
    Ok(Out { rate, ch, holds: 0, waiting: std::cell::Cell::new(false), s: st })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 16-bit stereo WAV at 44.1 kHz.
    fn write_wav(name: &str, samples: &[i16]) -> PathBuf {
        let data = samples.len() as u32 * 2;
        let mut b = Vec::new();
        for (k, v) in [(&b"RIFF"[..], 36 + data), (b"WAVEfmt ", 16)] {
            b.extend_from_slice(k);
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&[1, 0, 2, 0]);
        b.extend_from_slice(&44_100u32.to_le_bytes());
        b.extend_from_slice(&176_400u32.to_le_bytes());
        b.extend_from_slice(&[4, 0, 16, 0]);
        b.extend_from_slice(b"data");
        b.extend_from_slice(&data.to_le_bytes());
        samples.iter().for_each(|s| b.extend_from_slice(&s.to_le_bytes()));
        let p = std::env::temp_dir().join(format!("snowbeat-{}-{name}.wav", std::process::id()));
        std::fs::write(&p, b).unwrap();
        p
    }

    /// A loud song turned up by ReplayGain comes out of the limiter as the same tone, not a clipped one.
    #[test]
    fn a_boosted_song_reaches_the_limiter_unclipped() {
        let w = std::f64::consts::TAU * 441.0 / 44_100.0; // 100 samples a cycle
        let tone: Vec<i16> = (0..88_200).flat_map(|i| [((w * i as f64).sin() * 0.9 * 32_767.0) as i16; 2]).collect();
        let p = write_wav("boosted", &tone);
        let mut run = Run::new(Arc::new(Shared::default()));
        run.dec = Some(Decoder::open(&p).unwrap());
        run.cur_gain = 2.22;
        let mut pcm: Vec<f32> = std::iter::from_fn(|| run.decode_next_scaled()).flatten().collect();
        let mut dsp = crate::dsp::Dsp::default();
        dsp.set_rate(44_100);
        dsp.process(&mut pcm);
        let _ = std::fs::remove_file(p);
        let left: Vec<f64> = pcm.iter().step_by(2).skip(44_100).take(10_000).map(|x| *x as f64).collect();
        assert!(left.iter().all(|x| x.abs() <= 1.0));
        let (mut a, mut b) = (0.0, 0.0);
        for (i, x) in left.iter().enumerate() {
            a += x * (w * i as f64).sin() / 5_000.0;
            b += x * (w * i as f64).cos() / 5_000.0;
        }
        let rest = left.iter().enumerate().map(|(i, x)| (x - a * (w * i as f64).sin() - b * (w * i as f64).cos()).powi(2)).sum::<f64>() / 5_000.0;
        let distortion = (rest / (a * a + b * b)).sqrt();
        println!("distortion {:.2}%", distortion * 100.0);
        assert!(distortion < 0.02, "{distortion}"); // clipped first, it was 0.23
    }

    /// For `tools/spectrum_test.py`: plays songs into files instead of a loudspeaker, through everything the output gets:
    /// decoder, gain, in-app resampler, equalizer, limiter. Each line of the file RENDER is
    /// `song|out.f32|output rate, 0 for the song's own|gain in dB|equalizer setting or nothing`. SECONDS: no more than
    /// that of each.
    #[test]
    #[ignore]
    fn render() {
        for line in std::fs::read_to_string(std::env::var("RENDER").expect("RENDER=<list of songs>")).unwrap().lines() {
            let f: Vec<&str> = line.split('|').collect();
            let mut run = Run::new(Arc::new(Shared::default()));
            let dec = Decoder::open(std::path::Path::new(f[0])).unwrap();
            let own = dec.rate;
            let rate = Some(f[2].parse().unwrap()).filter(|&r: &u32| r > 0).unwrap_or(own);
            run.dec = Some(dec);
            run.resamp = (rate != own).then(|| StereoResampler::new(own, rate));
            run.cur_gain = 10f32.powf(f[3].parse::<f32>().unwrap() / 20.0);
            let sh = run.sh.clone();
            sh.out_ch.store(2, Relaxed);
            {
                let mut dsp = sh.dsp.lock().unwrap();
                dsp.set_rate(rate);
                dsp.set(crate::dsp::EqSettings::parse(f[4]));
            }
            let most = std::env::var("SECONDS").map_or(usize::MAX, |s| s.parse::<usize>().unwrap() * rate as usize * 8);
            let mut out: Vec<u8> = Vec::new();
            while out.len() < most
                && let Some(pcm) = run.decode_next_scaled()
            {
                sh.buf.lock().unwrap().extend(&pcm);
                let mut o = vec![0f32; pcm.len()];
                o.chunks_mut(962).for_each(|part| fill(&sh, part)); // an output's odd-sized helpings
                out.extend(o.iter().flat_map(|x| x.to_le_bytes()));
            }
            std::fs::write(f[1], out).unwrap();
            println!("rendered {} {rate}", f[1]);
        }
    }

    /// Songs with no audio in them, on repeat: the player stops, rather than starting them over without end. (With
    /// no output device it stops too, so this says nothing there.)
    #[test]
    fn a_queue_without_sound_stops_on_repeat() {
        let empty = write_wav("empty", &[]);
        for (queue, repeat) in [(vec![empty.clone()], Repeat::One), (vec![empty.clone(); 3], Repeat::All)] {
            let e = Engine::new();
            e.send(Cmd::SetRepeat(repeat));
            e.send(Cmd::Queue(queue, 0));
            std::thread::sleep(Duration::from_millis(700));
            let st = e.status();
            assert!(st.state == State::Stopped && !st.error.is_empty(), "{repeat:?}: {:?} {}", st.state, st.error);
        }
        let _ = std::fs::remove_file(empty);
    }

    /// Stop keeps the place for Play, so the song is counted when something else starts, not at Stop and at its end; the
    /// restored song isn't swapped for the next one by "Play next" on it; a seek past the end stays in the song.
    #[test]
    fn stop_counts_a_song_once_and_play_goes_on_with_it() {
        let songs = [write_wav("stop-a", &[0; 88_200]), write_wav("stop-b", &[0; 88_200])];
        let mut run = Run::new(Arc::new(Shared::default()));
        run.queue = songs.to_vec();
        let playing = |run: &mut Run| {
            run.state = State::Playing;
            run.dec = Some(Decoder::open(&songs[0]).unwrap());
            let mut s = run.sh.status.lock().unwrap();
            (s.state, s.rate, s.path, s.dur_ms, s.base_ms) = (State::Playing, 44_100, songs[0].to_string_lossy().into(), 1_000, 600);
        };
        playing(&mut run);
        run.handle(Cmd::Stop);
        assert!(run.sh.outcomes.lock().unwrap().is_empty() && run.unfinished.is_some());
        run.handle(Cmd::Enqueue { path: songs[0].clone(), play_next: true });
        assert_eq!((run.index, &run.queue), (0, &songs.to_vec()));
        run.handle(Cmd::JumpTo(1)); // something else (with or without an output device here)
        assert_eq!(run.sh.outcomes.lock().unwrap().len(), 1);
        run.out = None;
        run.sh.played.store(0, Relaxed);
        playing(&mut run);
        run.index = 0;
        run.dec_index = 0;
        run.state = State::Stopped; // so that it needs no output: GitHub's test machine has none
        run.seek(5_000);
        assert_eq!(run.sh.status.lock().unwrap().base_ms, 999);
        songs.iter().for_each(|p| drop(std::fs::remove_file(p)));
    }

    /// A song with a start marker starts there again when it repeats; another song, or a marker past the end, doesn't.
    #[test]
    fn a_repeat_starts_at_the_start_marker() {
        let p = write_wav("mark", &(0..44_100).flat_map(|i| [(i / 2) as i16; 2]).collect::<Vec<_>>());
        let mut run = Run::new(Arc::new(Shared::default()));
        for (path, start, want) in [(p.clone(), 500, 500), (p.clone(), 5_000, 0), (PathBuf::from("other"), 500, 0)] {
            run.handle(Cmd::SetMarks { path: path.to_string_lossy().into(), start, end: 0 });
            let mut d = Decoder::open(&p).unwrap();
            assert_eq!(run.to_start_mark(&p, &mut d), want);
            let first = d.next().unwrap()[0] * 32_768.0;
            assert!((first - want as f32 * 44.1 / 2.0).abs() < 2.0, "{first}");
        }
        let _ = std::fs::remove_file(p);
    }

    /// Repeat all, and the last songs are gone: round to the first one that opens, not a stop.
    #[test]
    fn repeat_all_goes_round_past_missing_songs() {
        let ok = write_wav("round", &[0; 8_820]);
        let gone = PathBuf::from("/nowhere/gone.wav");
        for (repeat, at) in [(Repeat::All, 0), (Repeat::Off, 2)] {
            let mut run = Run::new(Arc::new(Shared::default()));
            run.repeat = repeat;
            run.queue = vec![ok.clone(), gone.clone(), gone.clone()];
            run.start(1);
            // without an output device it stops, but at the song it had opened
            let opened = run.sh.status.lock().unwrap().error.is_empty() || run.state == State::Playing || run.index == at;
            assert!(opened && run.index == at, "{repeat:?}: {}", run.index);
        }
        let mut run = Run::new(Arc::new(Shared::default()));
        run.repeat = Repeat::All;
        run.queue = vec![gone.clone(); 3];
        run.start(0); // ends
        assert!(run.state == State::Stopped);
        let _ = std::fs::remove_file(ok);
    }

    /// The same with silence in the files, and "Skip silence" on, which throws all of it away.
    #[test]
    fn silent_songs_with_skip_silence_stop_on_repeat() {
        let silent = write_wav("silent", &[0; 88_200]);
        let e = Engine::new();
        e.send(Cmd::SetSkipSilence(true));
        e.send(Cmd::SetRepeat(Repeat::One));
        e.send(Cmd::Queue(vec![silent.clone()], 0));
        std::thread::sleep(Duration::from_millis(700));
        let st = e.status();
        let _ = std::fs::remove_file(silent);
        assert!(st.state == State::Stopped && !st.error.is_empty(), "{:?} {}", st.state, st.error);
    }

    /// Giving a song its own speed partway through keeps the place in it.
    #[test]
    fn a_songs_own_speed_keeps_the_place() {
        let p = write_wav("speed", &[0; 88_200]);
        let mut run = Run::new(Arc::new(Shared::default()));
        run.dec = Some(Decoder::open(&p).unwrap());
        run.queue = vec![p.clone()];
        run.state = State::Playing;
        {
            let mut s = run.sh.status.lock().unwrap();
            (s.state, s.rate) = (State::Playing, 44_100);
        }
        run.sh.played.store(44_100 * 120, Relaxed); // two minutes in
        let note = crate::decode::GainNote { speed: 1.5, ..Default::default() };
        crate::decode::GAIN_NOTES.lock().unwrap().insert(p.clone(), note);
        run.refresh_cur_gain();
        assert_eq!((snapshot(&run.sh).pos_ms, snapshot(&run.sh).song_speed), (120_000, 1.5));
        crate::decode::GAIN_NOTES.lock().unwrap().remove(&p);
        let _ = std::fs::remove_file(p);
    }

    /// Plays a 5.1 file (SURROUND_FILE) on the default output with "Surround output" on: it opens 6 channels.
    #[cfg(not(target_os = "android"))]
    #[test]
    #[ignore]
    fn surround_plays_on_six_channels() {
        let e = Engine::new();
        e.set_surround(true);
        e.send(Cmd::Queue(vec![std::env::var("SURROUND_FILE").unwrap().into()], 0));
        std::thread::sleep(Duration::from_millis(1500));
        let (st, ch, peak) = (e.status(), e.sh.out_ch.load(Relaxed), f32::from_bits(e.sh.out_peak.load(Relaxed)));
        println!("device max {} ch, output {ch} ch, {} ms in, state {:?}, peak {peak:.3}", max_out_channels(), st.pos_ms, st.state);
        assert_eq!(ch, 6);
        assert!(st.pos_ms > 900 && st.state == State::Playing && peak > 0.01); // the test file peaks at 0.02
        e.send(Cmd::Stop);
    }

    /// On a real output: with bit-perfect on, a crossfade into a song at another rate moves the output to that
    /// rate when the fade starts, the outgoing song's clock keeps going, and the next song plays at its own rate.
    #[test]
    #[ignore]
    fn bit_perfect_crossfade_switches_rate_at_the_fade() {
        let dir = std::env::temp_dir().join("snowbeat-bp-xfade");
        std::fs::create_dir_all(&dir).unwrap();
        let wav = |name: &str, rate: u32, secs: u32| {
            let n = rate * secs;
            let mut b = Vec::new();
            let data = n * 4;
            for (k, v) in [(&b"RIFF"[..], 36 + data), (b"WAVEfmt ", 16)] {
                b.extend_from_slice(k);
                b.extend_from_slice(&v.to_le_bytes());
            }
            b.extend_from_slice(&[1, 0, 2, 0]);
            b.extend_from_slice(&rate.to_le_bytes());
            b.extend_from_slice(&(rate * 4).to_le_bytes());
            b.extend_from_slice(&[4, 0, 16, 0]);
            b.extend_from_slice(b"data");
            b.extend_from_slice(&data.to_le_bytes());
            for i in 0..n {
                let v = ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 8000.0) as i16;
                b.extend_from_slice(&v.to_le_bytes());
                b.extend_from_slice(&v.to_le_bytes());
            }
            let p = dir.join(name).join("song.wav"); // a folder each: one folder is an album, played gaplessly
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b).unwrap();
            p
        };
        let (a, b) = (wav("a96.wav", 96_000, 8), wav("b44.wav", 44_100, 8));
        let e = Engine::new();
        e.send(Cmd::SetCrossfadeMs(4000));
        e.send(Cmd::Queue(vec![a, b], 0));
        std::thread::sleep(Duration::from_millis(800));
        e.reopen_output(2); // what the Android service does once the DAC is in bit-perfect mode
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(e.status().rate, 96_000);
        // the fade starts ~4 s in: the output moves to 44.1 kHz then, while song 1 is still the current song
        let mut seen = None;
        for _ in 0..60 {
            std::thread::sleep(Duration::from_millis(100));
            let st = e.status();
            if st.rate == 44_100 && seen.is_none() {
                seen = Some((st.index, st.pos_ms));
            }
        }
        let st = e.status();
        println!("switched at {seen:?}; now song {} at {} ms, {:?}, rate {}", st.index, st.pos_ms, st.state, st.rate);
        let (i, pos) = seen.expect("output never moved to 44.1 kHz");
        assert!(i == 0 && (3000..6500).contains(&pos), "the rate should change during song 1's fade");
        assert!(st.index == 1 && st.state == State::Playing && st.pos_ms > 1000);
        e.send(Cmd::Stop);
    }

    #[test]
    fn surround_layouts() {
        // 5.0 (L R C Ls Rs) onto 5.1: LFE silent
        assert_eq!(to_surround(&[1., 2., 3., 4., 5.], 5, 6), [1., 2., 3., 0., 4., 5.]);
        // quad onto 5.1
        assert_eq!(to_surround(&[1., 2., 3., 4.], 4, 6), [1., 2., 0., 0., 3., 4.]);
        // 6.1's back centre on both backs of 7.1
        assert_eq!(to_surround(&[1., 2., 3., 4., 5., 6., 7.], 7, 8), [1., 2., 3., 4., 5., 5., 6., 7.]);
        // 7.1 folded onto 5.1: sides into backs at -3 dB
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let v = to_surround(&[1., 2., 3., 4., 1., 1., 1., 1.], 8, 6);
        assert_eq!(&v[..4], [1., 2., 3., 4.]);
        assert!((v[4] - 2.0 * h).abs() < 1e-6 && (v[5] - 2.0 * h).abs() < 1e-6);
        // 5.1 stays as it is, frame by frame
        assert_eq!(to_surround(&[1., 2., 3., 4., 5., 6., 7., 8., 9., 10., 11., 12.], 6, 6).len(), 12);
    }

    /// A quiet tone of `secs` seconds as a WAV on the phone.
    #[cfg(target_os = "android")]
    fn tone_wav(name: &str, secs: u32) -> std::path::PathBuf {
        let wav = std::path::Path::new("/data/local/tmp").join(name);
        let rate = 44_100u32;
        let mut f = Vec::new();
        let data = rate * secs * 4;
        f.extend_from_slice(b"RIFF");
        f.extend_from_slice(&(36 + data).to_le_bytes());
        f.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
        f.extend_from_slice(&rate.to_le_bytes());
        f.extend_from_slice(&(rate * 4).to_le_bytes());
        f.extend_from_slice(&[4, 0, 16, 0]);
        f.extend_from_slice(b"data");
        f.extend_from_slice(&data.to_le_bytes());
        for n in 0..rate * secs {
            let v = ((n as f32 * 330.0 * std::f32::consts::TAU / rate as f32).sin() * 3000.0) as i16;
            f.extend_from_slice(&v.to_le_bytes());
            f.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(&wav, f).unwrap();
        wav
    }

    /// On the phone (adb): the last song is heard to its end, all of the seconds the offloaded output holds, and the
    /// position keeps to the clock all the way.
    #[cfg(target_os = "android")]
    #[test]
    #[ignore]
    fn offloaded_song_is_heard_to_its_end() {
        let wav = tone_wav("offload-end-test.wav", 30);
        let e = Engine::new();
        e.set_offload(true);
        e.send(Cmd::Queue(vec![wav.clone()], 0));
        while e.status().pos_ms == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let (t0, p0) = (Instant::now(), e.status().pos_ms as i64);
        let (mut off, mut seen) = (0i64, Instant::now());
        loop {
            let s = e.status();
            if s.state == State::Stopped {
                break;
            }
            let ahead = s.pos_ms as i64 - p0 - t0.elapsed().as_millis() as i64;
            if ahead.abs() > off.abs() {
                off = ahead;
            }
            if seen.elapsed() > Duration::from_secs(5) {
                println!("at {:?}: position {ahead} ms ahead of the clock", t0.elapsed());
                seen = Instant::now();
            }
            assert!(t0.elapsed() < Duration::from_secs(40), "never stops");
            std::thread::sleep(Duration::from_millis(20));
        }
        let heard = t0.elapsed().as_millis() as i64 + p0;
        println!("30 s song heard for {heard} ms; position at most {off} ms off");
        let _ = std::fs::remove_file(&wav);
        assert!((29_900..=31_000).contains(&heard), "stops when the sound ends: {heard}");
        assert!(off.abs() < 400, "position follows the clock: {off}");
    }

    /// On the phone (adb): with the offloaded output, the position is what's heard (not seconds ahead), and seek
    /// and pause act at once.
    #[cfg(target_os = "android")]
    #[test]
    #[ignore]
    fn offloaded_position_seek_and_pause() {
        let wav = tone_wav("offload-test.wav", 40);
        let e = Engine::new();
        e.set_offload(true);
        e.send(Cmd::Queue(vec![wav.clone()], 0));
        let pos = || e.status().pos_ms as i64;
        std::thread::sleep(Duration::from_secs(4));
        let p1 = pos();
        println!("after 4 s: {p1} ms");
        e.send(Cmd::Seek(20_000));
        std::thread::sleep(Duration::from_secs(2));
        let p2 = pos();
        println!("seek to 20 s, 2 s later: {p2} ms");
        e.send(Cmd::Pause);
        std::thread::sleep(Duration::from_millis(300));
        let p3 = pos();
        std::thread::sleep(Duration::from_secs(2));
        let p4 = pos();
        println!("paused: {p3} then {p4} ms");
        e.send(Cmd::Play);
        std::thread::sleep(Duration::from_secs(2));
        let p5 = pos();
        println!("2 s after play: {p5} ms");
        let _ = std::fs::remove_file(&wav);
        // held-but-unheard audio would read 7 s here
        assert!((3_300..=4_700).contains(&p1), "position follows what's heard: {p1}");
        assert!((20_700..=22_100).contains(&p2), "seek (the new output takes up to a second): {p2}");
        assert!((p4 - p3).abs() < 150, "pause holds: {p3} {p4}");
        // further on than the time it played: what the output held was skipped
        assert!((900..=2_100).contains(&(p5 - p4)), "resumes where it paused: {p4} {p5}");
        assert!(e.sh.offloaded.load(Relaxed), "still offloaded after a seek and a pause");
    }

    /// On the phone (adb, no app needed): does Android grant an offloaded PCM stream, and how big is its buffer?
    #[cfg(target_os = "android")]
    #[test]
    #[ignore]
    fn offload_probe() {
        use ndk::audio::*;
        use std::sync::atomic::AtomicU64;
        let phase = Arc::new(AtomicU64::new(0));
        let ph = phase.clone();
        let st = AudioStreamBuilder::new()
            .unwrap()
            .direction(AudioDirection::Output)
            .channel_count(2)
            .format(AudioFormat::PCM_Float)
            .sample_rate(44_100)
            .performance_mode(AudioPerformanceMode::__Unknown(13))
            .usage(AudioUsage::Media)
            .content_type(AudioContentType::Music)
            .data_callback(Box::new(move |_, data, frames| {
                let o = unsafe { std::slice::from_raw_parts_mut(data.cast::<f32>(), frames.max(0) as usize * 2) };
                for f in o.chunks_mut(2) {
                    let n = ph.fetch_add(1, Relaxed);
                    let v = (n as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 0.1;
                    f.fill(v);
                }
                AudioCallbackResult::Continue
            }))
            .open_stream()
            .expect("open");
        println!("mode granted {:?}, burst {}, capacity {}, size {}, per callback {:?}", st.performance_mode(), st.frames_per_burst(), st.buffer_capacity_in_frames(), st.buffer_size_in_frames(), st.frames_per_data_callback());
        let _ = st.set_buffer_size_in_frames(44_100 * 3); // ndk 0.9 gives the size it got as an error
        st.request_start().unwrap();
        let t0 = Instant::now();
        // `clock`: what the time since the start would have played; `heard`: the hardware's own timestamp
        let show = |what: &str| {
            let heard = st.timestamp(Clockid::Monotonic).map(|t| (t.frame_position, t.time_nanoseconds));
            println!("{what}: clock {} written {} read {} heard {heard:?} state {:?}", t0.elapsed().as_millis() * 441 / 10, st.frames_written(), st.frames_read(), st.state());
        };
        for _ in 0..8 {
            std::thread::sleep(Duration::from_millis(250));
            show("playing");
        }
        // does what it holds survive a pause? `jump`: how much further the sound got than the time it ran
        let at = || st.timestamp(Clockid::Monotonic).map(|t| t.frame_position).unwrap_or(-1);
        for (run, rest) in [(300, 300), (900, 1_000), (1_500, 2_500), (2_000, 100), (2_500, 1_000)] {
            std::thread::sleep(Duration::from_millis(run));
            st.request_pause().unwrap();
            std::thread::sleep(Duration::from_millis(rest));
            let (before, held) = (at(), st.frames_written() - at());
            st.request_start().unwrap();
            let t = Instant::now();
            std::thread::sleep(Duration::from_millis(400));
            let ran = t.elapsed().as_millis() as i64 * 441 / 10;
            println!("paused {rest} ms holding {held}: jump {} written {} read {}", at() - before - ran, st.frames_written(), st.frames_read());
        }
    }

    /// On the phone (adb): how long after closing a playing offloaded output does Android grant the next one?
    #[cfg(target_os = "android")]
    #[test]
    #[ignore]
    fn offload_reopen_probe() {
        use ndk::audio::*;
        let open = || {
            AudioStreamBuilder::new()
                .unwrap()
                .direction(AudioDirection::Output)
                .channel_count(2)
                .format(AudioFormat::PCM_Float)
                .sample_rate(44_100)
                .performance_mode(AudioPerformanceMode::__Unknown(13))
                .usage(AudioUsage::Media)
                .content_type(AudioContentType::Music)
                .data_callback(Box::new(|_, data, frames| {
                    unsafe { std::slice::from_raw_parts_mut(data.cast::<f32>(), frames.max(0) as usize * 2) }.fill(0.0);
                    AudioCallbackResult::Continue
                }))
                .open_stream()
                .ok()
                .filter(|s| s.performance_mode() == AudioPerformanceMode::__Unknown(13))
        };
        for how in ["close", "pause, close", "pause, flush, close", "stop, close", "close"] {
            let Some(st) = open() else { println!("{how}: no output to begin with"); std::thread::sleep(Duration::from_secs(3)); continue };
            let _ = st.set_buffer_size_in_frames(44_100 * 3);
            st.request_start().unwrap();
            std::thread::sleep(Duration::from_millis(2_000));
            let t = Instant::now();
            if how.starts_with("pause") {
                let _ = st.request_pause();
            }
            if how.contains("flush") {
                std::thread::sleep(Duration::from_millis(30));
                println!("flush from {:?}: {:?}", st.state(), st.request_flush());
            }
            if how.starts_with("stop") {
                let _ = st.request_stop();
            }
            drop(st);
            let closed = t.elapsed();
            let mut tries = 1;
            while t.elapsed() < Duration::from_secs(6) {
                if open().is_some() {
                    break;
                }
                tries += 1;
                std::thread::sleep(Duration::from_millis(40));
            }
            println!("{how}: closed after {closed:?}, next granted after {:?} ({tries} tries)", t.elapsed());
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    #[test]
    fn replay_gain_uses_tags_then_the_untagged_gain() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-fixtures/a-44k.flac");
        let mut d = Decoder::open(&path).unwrap();
        d.tags.rg_track = None;
        d.tags.rg_album = None;
        let db = |g: f32| 20.0 * g.log10();
        let untagged = compute_gain(&d, ReplayGainMode::Track, false, false, 0.0, -6.0);
        assert!((db(untagged) + 6.0).abs() < 0.01, "untagged file gets the untagged gain");
        assert!((db(compute_gain(&d, ReplayGainMode::Off, false, false, 2.0, -6.0)) - 2.0).abs() < 0.01, "RG off: preamp only");
        d.tags.rg_track = Some(-3.0);
        assert!((db(compute_gain(&d, ReplayGainMode::Track, false, false, 1.0, -6.0)) - (-2.0 + NORMALISED_LIFT_DB)).abs() < 0.01, "tagged: tag + lift + preamp");
        d.gain_note.user_db = 3.0;
        assert!((db(compute_gain(&d, ReplayGainMode::Track, false, false, 1.0, -6.0)) - (1.0 + NORMALISED_LIFT_DB)).abs() < 0.01, "plus the song's own offset");
        assert!((db(compute_gain(&d, ReplayGainMode::Off, false, false, 0.0, -6.0)) - 3.0).abs() < 0.01, "even with ReplayGain off");
        d.tags.rg_track = None;
        d.gain_note = crate::decode::GainNote { user_db: 0.0, scanned_db: Some(-4.0), speed: 0.0 };
        assert!((db(compute_gain(&d, ReplayGainMode::Track, false, false, 0.0, -6.0)) - (-4.0 + NORMALISED_LIFT_DB)).abs() < 0.01, "scanned gain beats the untagged default");
    }
}
