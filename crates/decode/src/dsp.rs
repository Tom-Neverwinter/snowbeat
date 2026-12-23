//! Output-stage DSP: a 10-band graphic equalizer with bass and treble shelves, then a peak limiter so boosts
//! don't clip. Runs on interleaved stereo f32 in the output callback, so changes are heard at once.

use std::f32::consts::PI;

/// Graphic EQ band centres in Hz.
pub const BANDS: [f32; 10] = [31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0];

/// Built-in presets: name and the ten band gains in dB.
pub const PRESETS: [(&str, [f32; 10]); 8] = [
    ("Flat", [0.0; 10]),
    ("Bass", [6.0, 5.0, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ("Treble", [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 4.0, 5.0, 6.0]),
    ("Vocal", [-2.0, -2.0, -1.0, 1.0, 3.0, 4.0, 3.0, 1.0, 0.0, -1.0]),
    ("Rock", [4.0, 3.0, 2.0, 0.0, -1.0, -1.0, 1.0, 3.0, 4.0, 4.0]),
    ("Pop", [-1.0, 1.0, 3.0, 4.0, 3.0, 0.0, -1.0, -1.0, 0.0, 1.0]),
    ("Classical", [3.0, 2.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0]),
    ("Road noise", [4.0, 3.0, 1.0, 0.0, 0.0, 1.0, 2.0, 2.0, 1.0, 0.0]),
];

/// Your saved presets as text, one per line: `name<TAB>g1,..,g10`. Same format for the setting and for the
/// export file, so a file can be edited by hand.
pub fn format_presets(p: &[(String, [f32; 10])]) -> String {
    p.iter()
        .map(|(n, g)| format!("{}\t{}", n.replace(['\t', '\n'], " "), g.map(|v| format!("{v:.1}")).join(",")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Reads [`format_presets`] text; skips lines that don't parse.
pub fn parse_presets(s: &str) -> Vec<(String, [f32; 10])> {
    s.lines()
        .filter_map(|l| {
            let (name, g) = l.split_once('\t')?;
            let v: Vec<f32> = g.split(',').map(|x| x.trim().parse::<f32>().map(|v| v.clamp(-12.0, 12.0))).collect::<Result<_, _>>().ok()?;
            Some((name.trim().to_string(), v.try_into().ok()?)).filter(|(n, _)| !n.is_empty())
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EqSettings {
    pub on: bool,
    /// dB per band, -12..12.
    pub gains: [f32; 10],
    /// Low shelf at 100 Hz and high shelf at 10 kHz, dB -12..12.
    pub bass: f32,
    pub treble: f32,
}

impl EqSettings {
    /// "on;g1,..,g10;bass;treble" for the settings table.
    pub fn to_setting(&self) -> String {
        let g: Vec<String> = self.gains.iter().map(|g| format!("{g:.1}")).collect();
        format!("{};{};{:.1};{:.1}", u8::from(self.on), g.join(","), self.bass, self.treble)
    }

    pub fn parse(s: &str) -> Self {
        let mut p = s.split(';');
        let on = p.next() == Some("1");
        let mut gains = [0.0; 10];
        for (g, v) in gains.iter_mut().zip(p.next().unwrap_or("").split(',')) {
            *g = v.parse::<f32>().unwrap_or(0.0).clamp(-12.0, 12.0);
        }
        let mut num = || p.next().and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0).clamp(-12.0, 12.0);
        let (bass, treble) = (num(), num());
        EqSettings { on, gains, bass, treble }
    }
}

/// Samples (256 frames) worked on at a time: small enough to stay in the CPU's first cache.
const BLOCK: usize = 512;

/// In f64: in f32 the low bands added noise at -70 dB (44.1 kHz) to -45 dB (192 kHz) and missed their curve.
#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    /// Per channel: x1, x2, y1, y2.
    z: [[f64; 4]; 2],
}

enum Kind {
    Peak,
    LowShelf,
    HighShelf,
    /// Band-pass with 0 dB at the centre (for measuring).
    BandPass,
}

impl Biquad {
    /// RBJ Audio EQ Cookbook coefficients; keeps the filter state so a change doesn't click.
    fn set(&mut self, kind: Kind, f0: f32, db: f32, q: f32, rate: f32) {
        let [f0, db, q, rate] = [f0, db, q, rate].map(f64::from);
        let a = 10f64.powf(db / 40.0);
        let w = 2.0 * std::f64::consts::PI * f0 / rate;
        let (sn, cs) = w.sin_cos();
        let (b0, b1, b2, a0, a1, a2) = match kind {
            Kind::Peak => {
                let al = sn / (2.0 * q);
                (1.0 + al * a, -2.0 * cs, 1.0 - al * a, 1.0 + al / a, -2.0 * cs, 1.0 - al / a)
            }
            Kind::BandPass => {
                let al = sn / (2.0 * q);
                (al, 0.0, -al, 1.0 + al, -2.0 * cs, 1.0 - al)
            }
            Kind::LowShelf | Kind::HighShelf => {
                // the given Q (AutoEQ's shelves), else shelf slope 1
                let al = if q > 0.0 { sn / (2.0 * q) } else { sn / 2.0 * std::f64::consts::SQRT_2 };
                let s = 2.0 * a.sqrt() * al;
                let sign = if matches!(kind, Kind::LowShelf) { 1.0 } else { -1.0 };
                let (ap, am) = (a + 1.0, a - 1.0);
                (
                    a * (ap - sign * am * cs + s),
                    sign * 2.0 * a * (am - sign * ap * cs),
                    a * (ap - sign * am * cs - s),
                    ap + sign * am * cs + s,
                    -sign * 2.0 * (am + sign * ap * cs),
                    ap + sign * am * cs - s,
                )
            }
        };
        (self.b0, self.b1, self.b2, self.a1, self.a2) = (b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0);
    }

    #[cfg(not(target_arch = "aarch64"))]
    fn run_block(&mut self, o: &mut [f32]) {
        for fr in o.as_chunks_mut::<2>().0 {
            *fr = [self.run(0, fr[0] as f64) as f32, self.run(1, fr[1] as f64) as f32];
        }
    }

    #[inline]
    fn run(&mut self, ch: usize, x: f64) -> f64 {
        let z = &mut self.z[ch];
        let y = self.b0 * x + self.b1 * z[0] + self.b2 * z[1] - self.a1 * z[2] - self.a2 * z[3];
        *z = [x, z[0], y, z[2]];
        y
    }
}

/// Filters interleaved stereo through `filters` in turn.
#[cfg(not(target_arch = "aarch64"))]
fn run_filters(filters: &mut [Biquad], o: &mut [f32]) {
    filters.iter_mut().for_each(|f| f.run_block(o));
}

/// Filters interleaved stereo through `filters` in turn, as [`Biquad::run`] does, but up to four filters at a time, each
/// a frame behind the one before: independent sums instead of one long chain, which is what a phone's small cores need
/// to be quick. Written out, as the compiler doesn't find it.
#[cfg(target_arch = "aarch64")]
fn run_filters(filters: &mut [Biquad], o: &mut [f32]) {
    for group in filters.chunks_mut(4) {
        // a loop for each size: a short group spends no time on filters that aren't there
        match group.len() {
            1 => run_group::<1>(group, o),
            2 => run_group::<2>(group, o),
            3 => run_group::<3>(group, o),
            _ => run_group::<4>(group, o),
        }
    }
}

/// `K` filters in turn. What the loop keeps has to fit the CPU's 32 vector registers, or it waits for memory on every
/// frame: so the numbers of the filters sit two to a register, each filter reads its input straight from the last output
/// of the one before, and two frames are done per round (then nothing has to be moved along).
#[cfg(target_arch = "aarch64")]
fn run_group<const K: usize>(group: &mut [Biquad], o: &mut [f32]) {
    use std::arch::aarch64::*;
    /// One filter's numbers: b0 b1, b2 a1, a2.
    type C = (float64x2_t, float64x2_t, float64x2_t);
    /// Its state, as in [`Biquad::z`]: left and right in each.
    type Z = [float64x2_t; 4];
    /// The newest output of the filter with state `z`, two back for input and output, from its input `x`.
    #[inline(always)]
    fn sum(c: &C, x: float64x2_t, [x1, x2, y1, y2]: Z) -> float64x2_t {
        // SAFETY: NEON is part of every aarch64 CPU
        unsafe {
            let y = vfmaq_laneq_f64::<1>(vmulq_laneq_f64::<0>(x2, c.1), x1, c.0);
            let y = vfmaq_laneq_f64::<0>(vfmsq_laneq_f64::<0>(y, y2, c.2), x, c.0);
            vfmsq_laneq_f64::<1>(y, y1, c.1)
        }
    }
    let (frames, _) = o.as_chunks_mut::<2>();
    let n = frames.len();
    // SAFETY: NEON as above; loads and stores go through arrays of exactly their size
    unsafe {
        let c: [C; K] = std::array::from_fn(|k| {
            let f = &group[k];
            (vld1q_f64([f.b0, f.b1].as_ptr()), vld1q_f64([f.b2, f.a1].as_ptr()), vdupq_n_f64(f.a2))
        });
        let mut z: [Z; K] = std::array::from_fn(|k| std::array::from_fn(|j| vld1q_f64([group[k].z[0][j], group[k].z[1][j]].as_ptr())));
        let load = |fr: &[f32; 2]| vcvt_f64_f32(vld1_f32(fr.as_ptr()));
        // round `at`: filter k does frame at - k, the last filter first, so each still finds the output it needs
        let one = |z: &mut [Z; K], frames: &mut [[f32; 2]], at: usize| {
            for k in (0..K).rev() {
                if at >= k && at - k < n {
                    let x = if k == 0 { load(&frames[at]) } else { z[k - 1][2] };
                    let y = sum(&c[k], x, z[k]);
                    z[k] = [x, z[k][0], y, z[k][2]];
                }
            }
            if at + 1 >= K && at + 1 - K < n {
                vst1_f32(frames[at + 1 - K].as_mut_ptr(), vcvt_f32_f64(z[K - 1][2]));
            }
        };
        let mut at = 0;
        while at < K - 1 {
            one(&mut z, frames, at);
            at += 1;
        }
        // every filter at work: two rounds at a time
        while at + 1 < n {
            let (a, b) = (load(&frames[at]), load(&frames[at + 1]));
            for k in (0..K).rev() {
                let x = if k == 0 { a } else { z[k - 1][2] };
                let y = sum(&c[k], x, z[k]);
                (z[k][1], z[k][3]) = (x, y);
            }
            vst1_f32(frames[at + 1 - K].as_mut_ptr(), vcvt_f32_f64(z[K - 1][3]));
            for k in (0..K).rev() {
                // the newest are now in the odd places
                let x = if k == 0 { b } else { z[k - 1][3] };
                let y = sum(&c[k], x, [z[k][1], z[k][0], z[k][3], z[k][2]]);
                (z[k][0], z[k][2]) = (x, y);
            }
            vst1_f32(frames[at + 2 - K].as_mut_ptr(), vcvt_f32_f64(z[K - 1][2]));
            at += 2;
        }
        while at < n + K - 1 {
            one(&mut z, frames, at);
            at += 1;
        }
        for (f, z) in group.iter_mut().zip(&z) {
            for (j, v) in z.iter().enumerate() {
                (f.z[0][j], f.z[1][j]) = (vgetq_lane_f64::<0>(*v), vgetq_lane_f64::<1>(*v));
            }
        }
    }
}

/// How left and right are mixed after the equalizer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stereo {
    #[default]
    Normal,
    /// Headphones: a little of each side, low-passed, reaches the other ear, as from speakers.
    Crossfeed,
    /// The side (L−R) signal raised for a wider image.
    Wide,
    /// The centre (where vocals usually sit) cancelled, the bass kept.
    VocalCut,
}

impl Stereo {
    pub const ALL: [Stereo; 4] = [Stereo::Normal, Stereo::Crossfeed, Stereo::Wide, Stereo::VocalCut];

    pub fn as_str(self) -> &'static str {
        match self {
            Stereo::Normal => "normal",
            Stereo::Crossfeed => "crossfeed",
            Stereo::Wide => "wide",
            Stereo::VocalCut => "vocal_cut",
        }
    }

    pub fn parse(s: &str) -> Self {
        Self::ALL.into_iter().find(|m| m.as_str() == s).unwrap_or_default()
    }

    pub fn label(self) -> &'static str {
        match self {
            Stereo::Normal => "Normal",
            Stereo::Crossfeed => "Crossfeed (headphones)",
            Stereo::Wide => "Wider",
            Stereo::VocalCut => "Vocal reduction",
        }
    }
}

/// Your own band layout, in place of the ten standard bands: any count, spread evenly (in octaves) from `lo` to `hi`.
#[derive(Clone, Debug, PartialEq)]
pub struct EqBands {
    pub lo: f32,
    pub hi: f32,
    /// dB per band, -12..12; its length is the band count.
    pub gains: Vec<f32>,
}

impl EqBands {
    pub fn new(n: usize, lo: f32, hi: f32) -> Self {
        EqBands { lo, hi, gains: vec![0.0; n.clamp(2, 31)] }
    }

    /// Each band's centre frequency.
    pub fn freqs(&self) -> Vec<f32> {
        let n = self.gains.len();
        let step = (self.hi / self.lo).log2() / (n - 1) as f32;
        (0..n).map(|i| self.lo * (step * i as f32).exp2()).collect()
    }

    /// The bands' Q, so neighbours meet: wider bands when there are fewer of them.
    fn q(&self) -> f32 {
        let bw = ((self.hi / self.lo).log2() / (self.gains.len() - 1) as f32).max(0.05);
        bw.exp2().sqrt() / (bw.exp2() - 1.0)
    }

    /// "lo;hi;g1,g2,..." for the settings table.
    pub fn to_setting(&self) -> String {
        let g: Vec<String> = self.gains.iter().map(|g| format!("{g:.1}")).collect();
        format!("{:.0};{:.0};{}", self.lo, self.hi, g.join(","))
    }

    pub fn parse(s: &str) -> Option<Self> {
        let mut p = s.split(';');
        let lo = p.next()?.parse::<f32>().ok()?.clamp(10.0, 2_000.0);
        let hi = p.next()?.parse::<f32>().ok()?.clamp(lo * 2.0, 22_000.0);
        let gains: Vec<f32> = p.next()?.split(',').map(|v| v.parse::<f32>().unwrap_or(0.0).clamp(-12.0, 12.0)).take(31).collect();
        (gains.len() >= 2).then_some(EqBands { lo, hi, gains })
    }
}

/// A look-ahead peak limiter: whatever raised the level (ReplayGain or the loudness lift, EQ, compression, reverb,
/// wide stereo) is brought under 0.95 instead of clipping in Android's mixer or a Bluetooth encoder. The audio is
/// delayed 2 ms; the gain follows the smallest gain any frame in that window needs, smoothed by a 2 ms moving average,
/// so it is fully down by the time a peak comes out (no overshoot, no clipping) and returns over ~150 ms. While no
/// frame needs limiting the gain is exactly 1 and samples pass through unchanged, only delayed.
#[derive(Default)]
pub struct Limiter {
    rate: u32,
    /// Look-ahead in frames.
    ahead: usize,
    /// The delayed frames, a ring of `ahead` frames.
    delay: Vec<f32>,
    /// Where the next frame goes in the rings.
    slot: usize,
    /// For the least gain needed over the last `ahead + 1` frames: this round's gains up to `slot`, and after it, for
    /// each frame of the last round, the least from there to that round's end.
    needs: Vec<f32>,
    /// The least of this round's gains.
    least: f32,
    /// The minimums' last `ahead` values and their sum, for the moving average.
    held: Vec<f32>,
    held_sum: f64,
    gain: f32,
    /// Let samples up to full scale through: bit-perfect output, where a song's own peaks are not to be touched.
    full_scale: bool,
    /// Frames in a row (at least) that needed no limiting.
    calm: usize,
}

impl Limiter {
    fn ceiling(&self) -> f32 {
        if self.full_scale { 1.0 } else { 0.95 }
    }

    fn reset(&mut self, rate: u32) {
        let ahead = (rate as usize / 500).max(1);
        *self = Limiter { full_scale: self.full_scale, rate, ahead, delay: vec![0.0; ahead * 2], needs: vec![1.0; ahead], least: 1.0, held: vec![1.0; ahead], held_sum: ahead as f64, gain: 1.0, ..Default::default() };
    }

    pub fn process(&mut self, o: &mut [f32], rate: u32) {
        if rate != self.rate || self.delay.is_empty() {
            self.reset(rate.max(1));
        }
        for block in o.chunks_mut(BLOCK) {
            // most music never needs limiting: once nothing held asks for less gain, only the delay is left to do
            let ceiling = self.ceiling();
            let idle = self.gain == 1.0 && self.calm > self.ahead * 2;
            if idle && !block.iter().fold(false, |over, x| over | (x.abs() > ceiling)) {
                self.delay_only(block);
            } else {
                self.limit(block);
            }
        }
    }

    fn delay_only(&mut self, o: &mut [f32]) {
        let mut at = self.slot * 2;
        for fr in o.as_chunks_mut::<2>().0 {
            let d = &mut self.delay[at..at + 2];
            (fr[0], fr[1], d[0], d[1]) = (d[0], d[1], fr[0], fr[1]);
            at += 2;
            if at == self.delay.len() {
                at = 0;
            }
        }
        self.slot = at / 2; // the gains kept are all 1 already
    }

    /// In short passes over a few frames at a time, each simple enough for the CPU to do several at once.
    fn limit(&mut self, mut o: &mut [f32]) {
        const N: usize = 64;
        let ceiling = self.ceiling();
        let release = 1.0 - (-1.0 / (0.15 * self.rate as f32)).exp();
        let per_frame = 1.0 / self.ahead as f64;
        while o.len() >= 2 {
            // up to where the rings wrap
            let n = (o.len() / 2).min(N).min(self.ahead - self.slot);
            let (part, rest) = o.split_at_mut(n * 2);
            o = rest;
            let part = part.as_chunks_mut::<2>().0;
            let ring = self.slot..self.slot + n;
            let mut gains = [1.0f32; N];
            let gains = &mut gains[..n];
            for (g, fr) in gains.iter_mut().zip(&*part) {
                let peak = fr[0].abs().max(fr[1].abs());
                *g = if peak > ceiling { ceiling / peak } else { 1.0 };
            }
            // the least gain needed over the look-ahead
            for (g, needs) in gains.iter_mut().zip(&mut self.needs[ring.clone()]) {
                let need = *g;
                self.least = self.least.min(need);
                *g = self.least.min(std::mem::replace(needs, need));
            }
            self.calm = if self.least < 1.0 { 0 } else { self.calm + n };
            // its moving average, which reaches a peak's gain exactly when that peak leaves the delay; summed exactly
            // (f32 gains fit an f64 without rounding), so it never drifts
            for (g, held) in gains.iter_mut().zip(&mut self.held[ring.clone()]) {
                self.held_sum += *g as f64 - std::mem::replace(held, *g) as f64;
                *g = ((self.held_sum * per_frame) as f32).min(1.0);
            }
            for g in gains.iter_mut() {
                let want = *g;
                self.gain = if want < self.gain { want } else { self.gain + (want - self.gain) * release };
                if self.gain > 0.99999 {
                    self.gain = 1.0;
                }
                *g = self.gain;
            }
            let delay = &mut self.delay.as_chunks_mut::<2>().0[ring];
            for ((fr, d), g) in part.iter_mut().zip(delay).zip(&*gains) {
                let old = std::mem::replace(d, *fr);
                *fr = [(old[0] * g).clamp(-1.0, 1.0), (old[1] * g).clamp(-1.0, 1.0)];
            }
            self.slot += n;
            if self.slot == self.ahead {
                for i in (0..self.ahead - 1).rev() {
                    self.needs[i] = self.needs[i].min(self.needs[i + 1]);
                }
                (self.slot, self.least) = (0, 1.0);
            }
        }
    }
}

/// The equalizer, limiter and stereo mode with their running state.
pub struct Dsp {
    /// Your own band layout, used instead of `settings.gains` when set.
    custom: Option<EqBands>,
    settings: EqSettings,
    rate: u32,
    filters: Vec<Biquad>,
    limiter: Limiter,
    stereo: Stereo,
    /// One-pole low-pass state: crossfeed's left and right, or vocal reduction's centre bass.
    lp: [f32; 2],
    /// Compression for noisy places (the car): on, and the level follower.
    comp: bool,
    comp_env: f32,
    reverb: Option<Reverb>,
    /// Headphone correction (AutoEQ parametric), its filters built for `rate`.
    param: Option<ParametricEq>,
    param_filters: Vec<Biquad>,
    /// `param_filters` are built for the current correction and rate (some may be left out: above 0.45 × rate)
    param_built: bool,
    /// The spectrum at the EQ's bands, measured only while someone looks (asked within the last second).
    analyzer: Vec<Biquad>,
    levels: [f32; 10],
    asked: Option<std::time::Instant>,
}

impl Default for Dsp {
    fn default() -> Self {
        Dsp {
            custom: None,
            settings: EqSettings::default(),
            rate: 48_000,
            filters: Vec::new(),
            limiter: Limiter::default(),
            stereo: Stereo::Normal,
            lp: [0.0; 2],
            comp: false,
            comp_env: 0.0,
            reverb: None,
            param: None,
            param_filters: Vec::new(),
            param_built: false,
            analyzer: Vec::new(),
            levels: [0.0; 10],
            asked: None,
        }
    }
}

impl Dsp {
    pub fn settings(&self) -> EqSettings {
        self.settings
    }

    pub fn set(&mut self, s: EqSettings) {
        self.settings = s;
        self.rebuild();
    }

    pub fn set_custom_bands(&mut self, b: Option<EqBands>) {
        self.custom = b;
        self.rebuild();
    }

    pub fn custom_bands(&self) -> Option<&EqBands> {
        self.custom.as_ref()
    }

    pub fn set_stereo(&mut self, m: Stereo) {
        self.stereo = m;
        self.lp = [0.0; 2];
    }

    pub fn stereo(&self) -> Stereo {
        self.stereo
    }

    pub fn set_parametric(&mut self, p: Option<ParametricEq>) {
        self.param = p;
        self.param_filters.clear();
        self.param_built = false;
    }

    pub fn parametric(&self) -> Option<&ParametricEq> {
        self.param.as_ref()
    }

    fn process_param(&mut self, o: &mut [f32]) {
        let Some(p) = &self.param else { return };
        let rate = self.rate as f32;
        // not by count: a filter left out above 0.45 × rate would rebuild them, state lost, every buffer
        if !self.param_built {
            self.param_built = true;
            self.param_filters = p
                .filters
                .iter()
                .filter(|f| f.freq < rate * 0.45)
                .map(|f| {
                    let mut b = Biquad::default();
                    b.set(f.kind_of(), f.freq, f.gain, f.q, rate);
                    b
                })
                .collect();
        }
        let pre = 10f32.powf(p.preamp / 20.0);
        for block in o.chunks_mut(BLOCK) {
            block.iter_mut().for_each(|x| *x *= pre);
            run_filters(&mut self.param_filters, block);
        }
    }

    pub fn set_reverb(&mut self, p: ReverbPreset) {
        self.reverb = (p != ReverbPreset::Off).then(|| Reverb::new(p, self.rate));
    }

    pub fn reverb(&self) -> ReverbPreset {
        self.reverb.as_ref().map_or(ReverbPreset::Off, |r| r.preset)
    }

    pub fn set_compress(&mut self, on: bool) {
        self.comp = on;
    }

    pub fn compress(&self) -> bool {
        self.comp
    }

    pub fn set_rate(&mut self, rate: u32) {
        if rate != self.rate {
            self.rate = rate;
            if let Some(r) = &self.reverb {
                self.reverb = Some(Reverb::new(r.preset, rate));
            }
            self.analyzer.clear();
            self.param_filters.clear();
            self.param_built = false;
            self.filters.clear(); // old state is for another rate
            self.rebuild();
        }
    }

    fn rebuild(&mut self) {
        let rate = self.rate as f32;
        let s = self.settings;
        // bands at or past ~Nyquist would be unstable; they drop out
        let (freqs, gains, q) = match &self.custom {
            Some(c) => (c.freqs(), c.gains.clone(), c.q()),
            None => (BANDS.to_vec(), s.gains.to_vec(), std::f32::consts::SQRT_2),
        };
        let mut want: Vec<(Kind, f32, f32, f32)> = freqs
            .into_iter()
            .zip(gains)
            .filter(|&(f, g)| g.abs() >= 0.05 && f < rate * 0.45)
            .map(|(f, g)| (Kind::Peak, f, g, q))
            .collect();
        if s.bass.abs() >= 0.05 {
            want.push((Kind::LowShelf, 100.0, s.bass, 0.0));
        }
        if s.treble.abs() >= 0.05 && 10_000.0 < rate * 0.45 {
            want.push((Kind::HighShelf, 10_000.0, s.treble, 0.0));
        }
        self.filters.resize(want.len(), Biquad::default());
        for (f, (kind, f0, db, q)) in self.filters.iter_mut().zip(want) {
            f.set(kind, f0, db, q, rate);
        }
    }

    /// Equalizer, effects and the stereo mode, then the limiter, on interleaved stereo in place. Only the limiter
    /// brings samples back under full scale: a stage that cut them off itself would distort.
    pub fn process(&mut self, o: &mut [f32]) {
        self.process_param(o);
        self.process_eq(o);
        if self.comp {
            self.process_comp(o);
        }
        if let Some(r) = &mut self.reverb {
            r.process(o);
        }
        self.process_stereo(o);
        self.process_limit(o);
        if self.asked.is_some_and(|t| t.elapsed().as_secs_f32() < 1.0) {
            self.analyze(o);
        }
    }

    /// The level at each EQ band, 0..1 (−60..0 dB), and keeps measuring for another second.
    pub fn spectrum(&mut self) -> [f32; 10] {
        self.asked = Some(std::time::Instant::now());
        self.levels
    }

    fn analyze(&mut self, o: &[f32]) {
        if self.analyzer.len() != BANDS.len() {
            self.analyzer = BANDS
                .iter()
                .map(|&f| {
                    let mut b = Biquad::default();
                    b.set(Kind::BandPass, f.min(self.rate as f32 * 0.45), 0.0, 1.4, self.rate as f32);
                    b
                })
                .collect();
        }
        let n = (o.len() / 2).max(1) as f32;
        for (k, b) in self.analyzer.iter_mut().enumerate() {
            let mut e = 0.0;
            for fr in o.chunks_exact(2) {
                let y = b.run(0, ((fr[0] + fr[1]) * 0.5) as f64) as f32;
                e += y * y;
            }
            let db = 10.0 * (e / n).max(1e-12).log10();
            let target = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
            let old = self.levels[k];
            // rise fast, fall slowly, like a meter
            self.levels[k] = if target > old { target } else { old + (target - old) * 0.15 };
        }
    }

    /// 3:1 above -30 dBFS with +9 dB make-up: quiet passages come up over road noise, loud ones don't get louder.
    fn process_comp(&mut self, o: &mut [f32]) {
        const THRESHOLD: f32 = 0.031_622_776; // -30 dB
        const MAKEUP: f32 = 2.818_383; // +9 dB
        let coef = |ms: f32| 1.0 - (-1.0 / (ms / 1000.0 * self.rate as f32)).exp();
        let (attack, release) = (coef(10.0), coef(250.0));
        for fr in o.as_chunks_mut::<2>().0 {
            let peak = fr[0].abs().max(fr[1].abs());
            let k = if peak > self.comp_env { attack } else { release };
            self.comp_env += k * (peak - self.comp_env);
            // 3:1 takes off two thirds of the dB over the threshold: a cube root squared, far cheaper than log and power
            let c = (THRESHOLD / self.comp_env.max(THRESHOLD)).cbrt();
            let g = MAKEUP * c * c;
            fr[0] *= g;
            fr[1] *= g;
        }
    }

    fn process_stereo(&mut self, o: &mut [f32]) {
        // one-pole low-pass coefficient for a corner frequency
        let k = |hz: f32| 1.0 - (-2.0 * PI * hz / self.rate as f32).exp();
        match self.stereo {
            Stereo::Normal => {}
            Stereo::Crossfeed => {
                // about -9 dB of the other side below ~700 Hz, normalized so a centred sound keeps its level
                let (a, c) = (0.35, k(700.0));
                for fr in o.as_chunks_mut::<2>().0 {
                    self.lp[0] += c * (fr[0] - self.lp[0]);
                    self.lp[1] += c * (fr[1] - self.lp[1]);
                    let (l, r) = (fr[0] + a * self.lp[1], fr[1] + a * self.lp[0]);
                    (fr[0], fr[1]) = (l / (1.0 + a), r / (1.0 + a));
                }
            }
            Stereo::Wide => {
                for fr in o.as_chunks_mut::<2>().0 {
                    let (m, side) = ((fr[0] + fr[1]) * 0.5, (fr[0] - fr[1]) * 0.5 * 1.6);
                    (fr[0], fr[1]) = (m + side, m - side);
                }
            }
            Stereo::VocalCut => {
                let c = k(150.0);
                for fr in o.as_chunks_mut::<2>().0 {
                    let (m, side) = ((fr[0] + fr[1]) * 0.5, (fr[0] - fr[1]) * 0.5);
                    self.lp[0] += c * (m - self.lp[0]);
                    (fr[0], fr[1]) = (self.lp[0] + side, self.lp[0] - side);
                }
            }
        }
    }

    /// Filters interleaved stereo in place, then limits peaks to just under full scale.
    fn process_eq(&mut self, o: &mut [f32]) {
        if !self.settings.on || self.filters.is_empty() {
            return;
        }
        for block in o.chunks_mut(BLOCK) {
            run_filters(&mut self.filters, block);
        }
    }

    /// Bit-perfect output: the limiter only acts on what is over full scale (a boost), and changes nothing else.
    pub fn set_full_scale(&mut self, on: bool) {
        self.limiter.full_scale = on;
    }

    /// The peak limiter, last in the chain and always on (see [`Limiter`]).
    fn process_limit(&mut self, o: &mut [f32]) {
        self.limiter.process(o, self.rate);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, amp: f32, rate: u32, secs: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        (0..n).flat_map(|i| {
            let v = (2.0 * PI * freq * i as f32 / rate as f32).sin() * amp;
            [v, v]
        }).collect()
    }

    /// Peak of the second half (after the filters settle).
    fn peak(v: &[f32]) -> f32 {
        v[v.len() / 2..].iter().fold(0.0f32, |m, x| m.max(x.abs()))
    }

    #[test]
    fn a_sudden_peak_is_caught_before_it_arrives() {
        // silence, then a full-scale-plus click: the look-ahead has the gain down when it comes out
        let mut d = Dsp::default();
        d.set_rate(48_000);
        let mut v = vec![0.0f32; 2000];
        v[1000] = 1.8;
        v[1001] = -1.8;
        d.process(&mut v);
        let p = v.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        assert!((p - 0.95).abs() < 1e-3, "click held at the ceiling: {p}");
        assert!(v[1000 + 192].abs() > 0.9, "and delayed by 96 frames");
    }

    #[test]
    fn block_processing_matches_sample_by_sample() {
        // quiet and loud stretches of odd lengths, different on each side
        let v: Vec<f32> = (0..60_000)
            .map(|i| (i as f32 * 0.037).sin() * if (i / 9_001) % 2 == 0 { 0.5 } else { 1.6 } * if i % 2 == 0 { 1.0 } else { 0.7 })
            .collect();
        let (mut fast, mut slow) = (v.clone(), v.clone());
        let (mut a, mut b) = (Limiter::default(), Limiter::default());
        b.reset(48_000);
        for part in fast.chunks_mut(1_234) {
            a.process(part, 48_000);
        }
        b.limit(&mut slow);
        assert!(fast == slow, "the limiter's shortcut changed the sound");

        // every group size, over blocks of any length
        for count in 1..=9 {
            let mut f = vec![Biquad::default(); count];
            for (i, f) in f.iter_mut().enumerate() {
                f.set(Kind::Peak, 60.0 * 2f32.powi(i as i32), 4.0 - i as f32, 1.4, 48_000.0);
            }
            let mut g = f.clone();
            let (mut fast, mut slow) = (v.clone(), v.clone());
            let mut rest = &mut fast[..];
            for frames in [1, 3, 4, 5, 256, 7].into_iter().cycle() {
                let (part, after) = rest.split_at_mut((frames * 2).min(rest.len()));
                run_filters(&mut f, part);
                rest = after;
                if rest.is_empty() {
                    break;
                }
            }
            for fr in slow.chunks_mut(2) {
                for (c, x) in fr.iter_mut().enumerate() {
                    *x = g.iter_mut().fold(*x as f64, |x, g| g.run(c, x)) as f32;
                }
            }
            // the last bit of a float may round differently (-130 dB)
            let worst = fast.iter().zip(&slow).fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
            assert!(worst < 5e-7, "{count} filters together changed the sound: {worst}");
        }
    }

    #[test]
    fn compression_is_three_to_one_above_minus_30_db() {
        for db in [-70.0f32, -40.0, -30.0, -29.0, -20.0, -12.0, -9.0] {
            let mut d = Dsp::default();
            d.set_rate(44_100);
            d.set_compress(true);
            let x = 10f32.powf(db / 20.0);
            let mut v = vec![x; 44_100 * 2 * 3];
            d.process_comp(&mut v); // steady level: the follower settles on it
            let got = 20.0 * v.last().unwrap().log10();
            let want = db + 9.0 - (db + 30.0).max(0.0) * 2.0 / 3.0;
            assert!((got - want).abs() < 0.01, "{db} dB in: {got} out, {want} expected");
        }
    }

    #[test]
    fn low_bands_stay_clean_at_high_sample_rates() {
        // 31 Hz +6 dB on a 31 Hz tone, against the same filter worked out here: the noise and a wrong curve both show
        for rate in [44_100.0f64, 192_000.0] {
            let (g, w) = (10f64.powf(6.0 / 40.0), 2.0 * std::f64::consts::PI * 31.0 / rate);
            let al = w.sin() / (2.0 * std::f32::consts::SQRT_2 as f64);
            let a0 = 1.0 + al / g;
            let c = [(1.0 + al * g) / a0, -2.0 * w.cos() / a0, (1.0 - al * g) / a0, -2.0 * w.cos() / a0, (1.0 - al / g) / a0];
            let v: Vec<f32> = (0..rate as usize * 2).flat_map(|i| [(w * i as f64).sin() as f32 * 0.3; 2]).collect();
            let mut f = [Biquad::default()];
            f[0].set(Kind::Peak, 31.0, 6.0, std::f32::consts::SQRT_2, rate as f32);
            let mut out = v.clone();
            out.chunks_mut(BLOCK).for_each(|b| run_filters(&mut f, b));
            let (mut z, mut err, mut sig) = ([0.0f64; 4], 0.0, 0.0);
            for (x, o) in v.iter().step_by(2).zip(out.iter().step_by(2)) {
                let x = *x as f64;
                let y = c[0] * x + c[1] * z[0] + c[2] * z[1] - c[3] * z[2] - c[4] * z[3];
                z = [x, z[0], y, z[2]];
                (err, sig) = (err + (y - *o as f64).powi(2), sig + y * y);
            }
            let db = 10.0 * (err / sig).log10();
            println!("{rate} Hz: error {db:.0} dB");
            assert!(db < -130.0, "{rate} Hz: {db:.0} dB");
        }
    }

    /// What each stage costs, in ns per frame (`--ignored --nocapture`; on the phone, `taskset 1` for a small core).
    #[test]
    #[ignore]
    fn cost_per_stage() {
        // noise with a slow swell, 10 s at 44.1 kHz; `loud` crosses the limiter's ceiling often, as mastered music does
        let mut seed = 1u32;
        let music = |amp: f32, seed: &mut u32| -> Vec<f32> {
            (0..882_000)
                .map(|i| {
                    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (*seed as f32 / u32::MAX as f32 - 0.5) * 2.0 * amp * (0.75 + 0.25 * (i as f32 * 1e-4).sin())
                })
                .collect()
        };
        let (calm, loud) = (music(0.5, &mut seed), music(1.3, &mut seed));
        let text: String = (1..=10).map(|i| format!("Filter {i}: ON PK Fc {} Hz Gain -2.0 dB Q 1.0\n", i * 300)).collect();
        let time = |what: &str, v: &[f32], set: &dyn Fn(&mut Dsp)| {
            let mut best = f64::MAX;
            for _ in 0..3 {
                let (mut d, mut v) = (Dsp::default(), v.to_vec());
                d.set_rate(44_100);
                set(&mut d);
                let t = std::time::Instant::now();
                v.chunks_mut(22_050).for_each(|b| d.process(b));
                best = best.min(t.elapsed().as_nanos() as f64 / (v.len() / 2) as f64);
                std::hint::black_box(&v);
            }
            println!("{what:<28} {best:7.1} ns/frame");
        };
        time("limiter, idle", &calm, &|_| ());
        time("limiter, working", &loud, &|_| ());
        time("+ 10-band EQ", &calm, &|d| d.set(EqSettings { on: true, gains: [1.0; 10], bass: 0.0, treble: 0.0 }));
        time("+ correction, 10 filters", &calm, &|d| d.set_parametric(ParametricEq::parse("x", &text)));
        time("+ compression", &calm, &|d| d.set_compress(true));
        time("+ crossfeed", &calm, &|d| d.set_stereo(Stereo::Crossfeed));
    }

    #[test]
    fn a_boosted_song_is_limited_not_clipped_with_the_eq_off() {
        // +3 dB of loudness boost on a song that already peaks at 0.95: 1.34 into the chain, EQ off
        let mut d = Dsp::default();
        d.set_rate(48_000);
        let mut v = sine(1000.0, 1.34, 48_000, 1.0);
        d.process(&mut v);
        // every sample, the first transient included, stays at the ceiling: nothing reaches full scale
        let p = v.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        assert!(p <= 0.95 + 1e-4 && peak(&v) > 0.9, "held at the ceiling: {p}");
        // no flat tops: a limited sine is still a sine, so no run of equal samples at the peak
        let flat = v.windows(4).filter(|w| w.iter().all(|x| (x.abs() - p).abs() < 1e-6)).count();
        assert_eq!(flat, 0, "hard-clipped samples");
    }

    fn eq(gains: [f32; 10], bass: f32, treble: f32) -> Dsp {
        let mut d = Dsp::default();
        d.set_rate(48_000);
        d.set(EqSettings { on: true, gains, bass, treble });
        d
    }

    fn stereo(m: Stereo) -> Dsp {
        let mut d = Dsp::default();
        d.set_rate(48_000);
        d.set_stereo(m);
        d
    }

    /// Peak of one channel (0 = left) over the second half.
    fn ch_peak(v: &[f32], ch: usize) -> f32 {
        v[v.len() / 2..].iter().skip(ch).step_by(2).fold(0.0f32, |m, x| m.max(x.abs()))
    }

    #[test]
    fn crossfeed_sends_low_left_into_the_right_ear() {
        let mut v: Vec<f32> = sine(200.0, 0.5, 48_000, 0.5).chunks(2).flat_map(|f| [f[0], 0.0]).collect();
        stereo(Stereo::Crossfeed).process(&mut v);
        let (l, r) = (ch_peak(&v, 0), ch_peak(&v, 1));
        assert!(r > 0.05 && r < l * 0.5, "left {l:.3} right {r:.3}");
        // a centred sound keeps its level
        let mut c = sine(200.0, 0.5, 48_000, 0.5);
        stereo(Stereo::Crossfeed).process(&mut c);
        assert!((ch_peak(&c, 0) - 0.5).abs() < 0.03, "centre {:.3}", ch_peak(&c, 0));
    }

    #[test]
    fn wide_leaves_mono_alone_and_widens_sides() {
        let mut m = sine(500.0, 0.4, 48_000, 0.2);
        stereo(Stereo::Wide).process(&mut m);
        assert!((ch_peak(&m, 0) - 0.4).abs() < 1e-3);
        let mut side: Vec<f32> = sine(500.0, 0.2, 48_000, 0.2).chunks(2).flat_map(|f| [f[0], -f[0]]).collect();
        stereo(Stereo::Wide).process(&mut side);
        assert!((ch_peak(&side, 0) - 0.32).abs() < 0.01, "side {:.3}", ch_peak(&side, 0));
    }

    #[test]
    fn vocal_cut_removes_the_centre_and_keeps_the_bass() {
        let mut voice = sine(1000.0, 0.5, 48_000, 0.5);
        stereo(Stereo::VocalCut).process(&mut voice);
        assert!(ch_peak(&voice, 0) < 0.08, "centre 1 kHz left at {:.3}", ch_peak(&voice, 0));
        let mut bass = sine(40.0, 0.5, 48_000, 0.5);
        stereo(Stereo::VocalCut).process(&mut bass);
        assert!(ch_peak(&bass, 0) > 0.4, "40 Hz bass {:.3}", ch_peak(&bass, 0));
        assert_eq!(Stereo::parse("vocal_cut"), Stereo::VocalCut);
        assert_eq!(Stereo::parse("junk"), Stereo::Normal);
    }

    #[test]
    fn a_band_boosts_its_frequency_and_leaves_others() {
        let mut g = [0.0; 10];
        g[5] = 6.0; // 1 kHz
        let mut d = eq(g, 0.0, 0.0);
        let mut at = sine(1000.0, 0.25, 48_000, 0.5);
        d.process(&mut at);
        let db = 20.0 * (peak(&at) / 0.25).log10();
        assert!((db - 6.0).abs() < 0.3, "1 kHz gain {db:.2} dB");

        let mut d = eq(g, 0.0, 0.0);
        let mut far = sine(60.0, 0.25, 48_000, 0.5);
        d.process(&mut far);
        let db = 20.0 * (peak(&far) / 0.25).log10();
        assert!(db.abs() < 0.5, "60 Hz moved {db:.2} dB");
    }

    #[test]
    fn shelves_lift_their_ends() {
        let mut d = eq([0.0; 10], 6.0, 0.0);
        let mut low = sine(40.0, 0.25, 48_000, 1.0);
        d.process(&mut low);
        assert!(20.0 * (peak(&low) / 0.25).log10() > 5.0);
        let mut d = eq([0.0; 10], 0.0, -6.0);
        let mut high = sine(15_000.0, 0.25, 48_000, 0.5);
        d.process(&mut high);
        assert!(20.0 * (peak(&high) / 0.25).log10() < -5.0);
    }

    #[test]
    fn off_or_flat_is_bit_exact_and_the_limiter_holds_peaks() {
        // the limiter delays by 2 ms (96 frames at 48 kHz); otherwise samples are untouched
        let orig = sine(440.0, 0.9, 48_000, 0.2);
        let shifted = |v: &[f32], frames: usize| v[frames * 2..].to_vec();
        let mut v = orig.clone();
        eq([0.0; 10], 0.0, 0.0).process(&mut v);
        assert_eq!(shifted(&v, 96), orig[..orig.len() - 192].to_vec());
        assert!(v[..192].iter().all(|&x| x == 0.0));
        let mut d = eq([12.0; 10], 12.0, 12.0);
        d.settings.on = false;
        let mut v = orig.clone();
        d.process(&mut v);
        assert_eq!(shifted(&v, 96), orig[..orig.len() - 192].to_vec());

        let mut d = eq([12.0; 10], 0.0, 0.0);
        let mut loud = sine(440.0, 0.9, 48_000, 0.5);
        d.process(&mut loud);
        assert!(loud.iter().all(|x| x.abs() <= 1.0));
        assert!(peak(&loud) > 0.9, "limited, not silenced");
    }

    #[test]
    fn saved_presets_round_trip_and_skip_bad_lines() {
        let p = vec![("Car".to_string(), PRESETS[7].1), ("Tab\there".to_string(), [1.5; 10])];
        let text = format_presets(&p);
        let back = parse_presets(&format!("{text}\njunk\nshort\t1,2\n\t{}", "0,".repeat(9) + "0"));
        assert_eq!(back, vec![p[0].clone(), ("Tab here".to_string(), [1.5; 10])]);
    }

    #[test]
    fn settings_round_trip() {
        let s = EqSettings { on: true, gains: PRESETS[4].1, bass: 3.0, treble: -2.5 };
        assert_eq!(EqSettings::parse(&s.to_setting()), s);
        assert_eq!(EqSettings::parse(""), EqSettings::default());
    }
}

/// Tempo change without a pitch change (WSOLA): 40 ms Hann-windowed pieces laid 20 ms apart, each read from
/// `tempo` × further along the input, nudged up to ±10 ms to where it best matches the audio it overlaps.
pub struct TimeStretch {
    tempo: f64,
    n: usize,
    hs: usize,
    search: usize,
    window: Vec<f32>,
    /// Interleaved stereo input not yet used.
    input: Vec<f32>,
    /// Where the next piece is read from, in frames of `input`.
    pos: f64,
    /// The windowed second half of the last piece, added under the next one.
    overlap: Vec<f32>,
    /// What naturally followed the last piece in the input: the next piece should look like this.
    follow: Vec<f32>,
}

impl TimeStretch {
    pub fn new(rate: u32, tempo: f32) -> Self {
        let n = (rate as usize / 25).max(64) & !1; // 40 ms, even
        let hs = n / 2;
        // periodic Hann: two copies half a window apart add up to exactly 1
        let window = (0..n).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos()).collect();
        TimeStretch {
            tempo: tempo.clamp(0.25, 4.0) as f64,
            n,
            hs,
            search: rate as usize / 100,
            window,
            input: Vec::new(),
            pos: 0.0,
            overlap: vec![0.0; hs * 2],
            follow: Vec::new(),
        }
    }

    pub fn process(&mut self, stereo: &[f32]) -> Vec<f32> {
        self.input.extend_from_slice(stereo);
        let frames = |v: &Vec<f32>| v.len() / 2;
        let mut out = Vec::new();
        while (self.pos as usize) + self.n + self.search < frames(&self.input) {
            let center = self.pos as usize;
            let start = if self.follow.is_empty() { center } else { self.best_match(center) };
            for i in 0..self.hs {
                for c in 0..2 {
                    out.push(self.overlap[i * 2 + c] + self.input[(start + i) * 2 + c] * self.window[i]);
                }
            }
            for i in self.hs..self.n {
                for c in 0..2 {
                    self.overlap[(i - self.hs) * 2 + c] = self.input[(start + i) * 2 + c] * self.window[i];
                }
            }
            self.follow = self.input[(start + self.hs) * 2..(start + self.hs * 2) * 2].to_vec();
            self.pos += self.hs as f64 * self.tempo;
            // drop input no later piece can reach
            let keep_from = (self.pos as usize).saturating_sub(self.search).min(start + self.hs);
            if keep_from > 0 {
                self.input.drain(..keep_from * 2);
                self.pos -= keep_from as f64;
            }
        }
        out
    }

    /// The start near `center` whose first half-window best matches `follow` (cross-correlation on the mid signal).
    fn best_match(&self, center: usize) -> usize {
        let lo = center.saturating_sub(self.search);
        let hi = center + self.search;
        let mut best = (f32::MIN, center);
        for s in (lo..=hi).step_by(2) {
            let mut dot = 0.0;
            for i in (0..self.hs).step_by(2) {
                let a = self.input[(s + i) * 2] + self.input[(s + i) * 2 + 1];
                let b = self.follow[i * 2] + self.follow[i * 2 + 1];
                dot += a * b;
            }
            if dot > best.0 {
                best = (dot, s);
            }
        }
        best.1
    }
}

/// One filter of a parametric EQ.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParamFilter {
    /// "PK", "LSC" or "HSC".
    pub kind: char,
    pub freq: f32,
    pub gain: f32,
    pub q: f32,
}

impl ParamFilter {
    fn kind_of(&self) -> Kind {
        match self.kind {
            'L' => Kind::LowShelf,
            'H' => Kind::HighShelf,
            _ => Kind::Peak,
        }
    }
}

/// A parametric EQ such as AutoEQ's headphone corrections.
#[derive(Clone, Debug, PartialEq)]
pub struct ParametricEq {
    pub name: String,
    pub preamp: f32,
    pub filters: Vec<ParamFilter>,
}

impl ParametricEq {
    /// AutoEQ's / Equalizer APO's `ParametricEQ.txt`:
    /// `Preamp: -6.2 dB` and `Filter 1: ON PK Fc 105 Hz Gain -2.2 dB Q 0.70` (also LSC/LS and HSC/HS).
    pub fn parse(name: &str, text: &str) -> Option<Self> {
        let mut preamp: f32 = 0.0;
        let mut filters = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("Preamp:") {
                preamp = v.trim().trim_end_matches("dB").trim().parse().unwrap_or(0.0);
                continue;
            }
            let Some((_, spec)) = line.split_once(':') else { continue };
            let w: Vec<&str> = spec.split_whitespace().collect();
            if !line.starts_with("Filter") || w.first() != Some(&"ON") {
                continue;
            }
            let kind = match w.get(1).copied() {
                Some("PK" | "PEQ") => 'P',
                Some("LSC" | "LS") => 'L',
                Some("HSC" | "HS") => 'H',
                _ => continue,
            };
            let after = |key: &str| w.iter().position(|x| *x == key).and_then(|i| w.get(i + 1)).and_then(|v| v.parse::<f32>().ok());
            let (Some(freq), Some(gain)) = (after("Fc"), after("Gain")) else { continue };
            let q = after("Q").unwrap_or(if kind == 'P' { 1.0 } else { 0.0 });
            filters.push(ParamFilter { kind, freq, gain: gain.clamp(-24.0, 24.0), q: q.clamp(if kind == 'P' { 0.05 } else { 0.0 }, 20.0) }); // a peak at Q 0 divides by zero
        }
        (!filters.is_empty()).then(|| ParametricEq { name: name.to_string(), preamp: preamp.clamp(-30.0, 12.0), filters })
    }
}

#[cfg(test)]
#[test]
fn autoeq_file_parses_and_shapes_the_sound() {
    let text = "Preamp: -6.4 dB\nFilter 1: ON LSC Fc 105 Hz Gain 6.0 dB Q 0.70\nFilter 2: ON PK Fc 3000 Hz Gain -5.0 dB Q 2.00\nFilter 3: OFF PK Fc 50 Hz Gain 3 dB Q 1\nFilter 4: ON HSC Fc 10000 Hz Gain 2.0 dB Q 0.70\n";
    let p = ParametricEq::parse("HD 600", text).unwrap();
    assert_eq!(p.preamp, -6.4);
    assert_eq!(p.filters.len(), 3, "the OFF filter is left out");
    assert_eq!((p.filters[1].kind, p.filters[1].freq, p.filters[1].gain, p.filters[1].q), ('P', 3000.0, -5.0, 2.0));
    let level = |hz: f32| {
        let mut d = Dsp::default();
        d.set_parametric(Some(p.clone()));
        let mut buf: Vec<f32> = (0..48_000).flat_map(|i| [0.1 * (2.0 * PI * hz * i as f32 / 48_000.0).sin(); 2]).collect();
        d.process(&mut buf);
        let t = &buf[24_000..];
        20.0 * ((t.iter().map(|x| x * x).sum::<f32>() / t.len() as f32).sqrt() / (0.1 / 2f32.sqrt())).log10()
    };
    assert!((level(40.0) - (6.0 - 6.4)).abs() < 0.6, "bass shelf + preamp: {}", level(40.0));
    assert!((level(3000.0) - (-5.0 - 6.4)).abs() < 0.6, "the dip: {}", level(3000.0));
    assert!(ParametricEq::parse("x", "nothing here").is_none());
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReverbPreset {
    #[default]
    Off,
    Room,
    Hall,
    Church,
}

impl ReverbPreset {
    pub const ALL: [ReverbPreset; 4] = [ReverbPreset::Off, ReverbPreset::Room, ReverbPreset::Hall, ReverbPreset::Church];

    pub fn as_str(self) -> &'static str {
        match self {
            ReverbPreset::Off => "",
            ReverbPreset::Room => "room",
            ReverbPreset::Hall => "hall",
            ReverbPreset::Church => "church",
        }
    }

    pub fn parse(s: &str) -> Self {
        Self::ALL.into_iter().find(|p| p.as_str() == s).unwrap_or_default()
    }

    pub fn label(self) -> &'static str {
        match self {
            ReverbPreset::Off => "Off",
            ReverbPreset::Room => "Room",
            ReverbPreset::Hall => "Hall",
            ReverbPreset::Church => "Church",
        }
    }

    /// Room size (comb feedback), damping and wet level.
    fn params(self) -> (f32, f32, f32) {
        match self {
            ReverbPreset::Off => (0.0, 0.0, 0.0),
            ReverbPreset::Room => (0.70, 0.45, 0.18),
            ReverbPreset::Hall => (0.84, 0.30, 0.25),
            ReverbPreset::Church => (0.92, 0.20, 0.30),
        }
    }
}

/// Freeverb's layout: eight damped comb filters into four all-passes per channel, the right side's delays a little
/// longer so the two sides decorrelate.
struct Reverb {
    preset: ReverbPreset,
    combs: [Vec<(Vec<f32>, usize, f32)>; 2],
    passes: [Vec<(Vec<f32>, usize)>; 2],
    feedback: f32,
    damp: f32,
    wet: f32,
}

impl Reverb {
    fn new(preset: ReverbPreset, rate: u32) -> Self {
        // Freeverb's tunings are for 44.1 kHz
        let scale = |n: usize, spread: usize| ((n + spread) as f32 * rate as f32 / 44_100.0) as usize;
        const COMBS: [usize; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
        const PASSES: [usize; 4] = [556, 441, 341, 225];
        let (feedback, damp, wet) = preset.params();
        let side = |spread| {
            (
                COMBS.iter().map(|&n| (vec![0.0; scale(n, spread).max(1)], 0, 0.0)).collect(),
                PASSES.iter().map(|&n| (vec![0.0; scale(n, spread).max(1)], 0)).collect(),
            )
        };
        let ((cl, pl), (cr, pr)) = (side(0), side(23));
        Reverb { preset, combs: [cl, cr], passes: [pl, pr], feedback, damp, wet }
    }

    fn process(&mut self, o: &mut [f32]) {
        for fr in o.as_chunks_mut::<2>().0 {
            let input = (fr[0] + fr[1]) * 0.015; // Freeverb's fixed input gain
            for ch in 0..2 {
                let mut out = 0.0;
                for (buf, i, lp) in &mut self.combs[ch] {
                    let y = buf[*i];
                    *lp = y * (1.0 - self.damp) + *lp * self.damp;
                    buf[*i] = input + *lp * self.feedback;
                    *i = (*i + 1) % buf.len();
                    out += y;
                }
                for (buf, i) in &mut self.passes[ch] {
                    let b = buf[*i];
                    buf[*i] = out + b * 0.5;
                    *i = (*i + 1) % buf.len();
                    out = b - out;
                }
                fr[ch] += out * self.wet * 3.0;
            }
        }
    }
}

#[cfg(test)]
#[test]
fn spectrum_shows_a_tone_in_its_band() {
    let mut d = Dsp::default();
    d.spectrum(); // start measuring
    let mut buf: Vec<f32> = (0..24_000).flat_map(|i| [0.5 * (2.0 * PI * 1000.0 * i as f32 / 48_000.0).sin(); 2]).collect();
    d.process(&mut buf);
    let lv = d.spectrum();
    let peak = lv.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0;
    assert_eq!(BANDS[peak], 1000.0, "{lv:?}");
    assert!(lv[peak] > lv[0] + 0.3 && lv[peak] > lv[9] + 0.3);
}

#[cfg(test)]
#[test]
fn reverb_leaves_a_tail_after_a_click() {
    let mut d = Dsp::default();
    d.set_reverb(ReverbPreset::Hall);
    let mut buf = vec![0.0f32; 48_000 * 2];
    buf[0] = 0.8;
    buf[1] = 0.8;
    d.process(&mut buf);
    let energy = |s: &[f32]| s.iter().map(|x| x * x).sum::<f32>();
    assert!(energy(&buf[24_000..48_000]) > 1e-4, "still ringing a quarter second later");
    assert!(buf.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
    d.set_reverb(ReverbPreset::Off);
    let mut quiet = vec![0.25f32; 512];
    d.process(&mut quiet);
    // after the limiter's 2 ms (96 frames) of delay, which still holds the end of the tail
    assert!(quiet[192..].iter().all(|&x| x == 0.25), "off is untouched");
}

/// The car profile's equalizer: a little more low end and presence to cut through road noise.
pub const ROAD_EQ: EqSettings = EqSettings { on: true, gains: [3.0, 3.0, 2.0, 0.0, -1.0, 0.0, 1.5, 2.5, 1.5, 0.0], bass: 0.0, treble: 0.0 };

#[cfg(test)]
#[test]
fn compression_brings_quiet_parts_up_more_than_loud_ones() {
    let level = |amp: f32| {
        let mut d = Dsp::default();
        d.set_compress(true);
        let mut buf: Vec<f32> = (0..48_000).flat_map(|i| [amp * (i as f32 * 0.05).sin(); 2]).collect();
        d.process(&mut buf);
        let tail = &buf[48_000..];
        20.0 * (tail.iter().map(|x| x * x).sum::<f32>() / tail.len() as f32).sqrt().log10() - 20.0 * (amp / 2f32.sqrt()).log10()
    };
    let (quiet, loud) = (level(0.01), level(0.5));
    assert!(quiet > 8.0, "quiet part raised: {quiet} dB");
    assert!(loud < 0.0, "loud part not raised: {loud} dB");
}

#[cfg(test)]
mod stretch_tests {
    use super::*;

    fn tone(rate: u32, hz: f32, secs: f32) -> Vec<f32> {
        (0..(rate as f32 * secs) as usize).flat_map(|i| {
            let v = 0.5 * (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin();
            [v, v]
        })
        .collect()
    }

    fn crossings_per_sec(s: &[f32], rate: u32) -> f32 {
        let l: Vec<f32> = s.chunks_exact(2).map(|f| f[0]).collect();
        let n = l.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        n as f32 / (l.len() as f32 / rate as f32)
    }

    #[test]
    fn tempo_changes_length_but_not_pitch() {
        let rate = 48_000;
        let input = tone(rate, 440.0, 4.0);
        for tempo in [0.5f32, 1.5, 2.0] {
            let mut ts = TimeStretch::new(rate, tempo);
            let mut out = Vec::new();
            for chunk in input.chunks(4096) {
                out.extend(ts.process(chunk));
            }
            let want = 4.0 / tempo;
            let got = out.len() as f32 / 2.0 / rate as f32;
            assert!((got - want).abs() < 0.1, "tempo {tempo}: {got} s, wanted {want}");
            let hz = crossings_per_sec(&out[rate as usize..], rate);
            assert!((hz - 440.0).abs() < 8.0, "tempo {tempo}: {hz} Hz");
        }
    }
}

#[test]
fn custom_bands_spread_evenly_and_boost_their_own_frequency() {
    let b = EqBands::new(31, 20.0, 20_000.0);
    let f = b.freqs();
    assert_eq!(f.len(), 31);
    assert!((f[0] - 20.0).abs() < 0.01 && (f[30] - 20_000.0).abs() < 1.0, "{f:?}");
    assert!((b.q() - 4.32).abs() < 0.05, "a third of an octave: {}", b.q());
    assert_eq!(EqBands::parse(&b.to_setting()), Some(b.clone()));
    assert_eq!(EqBands::parse("100;50;1"), None, "one band isn't a layout");
    // +12 dB at the 5th of 9 bands, 100 Hz..25.6 kHz: the 1.6 kHz band → a 1.6 kHz tone gets louder, 100 Hz doesn't
    let mut c = EqBands::new(9, 100.0, 25_600.0);
    c.gains[4] = 12.0;
    assert!((c.freqs()[4] - 1600.0).abs() < 1.0);
    let rms = |hz: f32, c: Option<EqBands>| {
        let mut d = Dsp::default();
        d.set(EqSettings { on: true, ..EqSettings::default() });
        d.set_custom_bands(c);
        d.set_rate(48_000);
        let mut buf: Vec<f32> = (0..48_000).flat_map(|i| [(i as f32 * hz * std::f32::consts::TAU / 48_000.0).sin() * 0.05; 2]).collect();
        d.process(&mut buf);
        (buf[24_000..].iter().map(|v| v * v).sum::<f32>() / 24_000.0).sqrt()
    };
    assert!(rms(1600.0, Some(c.clone())) > rms(1600.0, None) * 3.0);
    assert!((rms(100.0, Some(c)) / rms(100.0, None) - 1.0).abs() < 0.1);
}

/// A correction with a filter too high for the rate (left out) still keeps its filters' state between buffers.
#[cfg(test)]
#[test]
fn parametric_keeps_state_when_a_filter_is_left_out() {
    let eq = ParametricEq {
        name: "t".into(),
        preamp: 0.0,
        filters: vec![ParamFilter { kind: 'P', freq: 100.0, gain: -12.0, q: 2.0 }, ParamFilter { kind: 'P', freq: 11_800.0, gain: 2.0, q: 2.0 }],
    };
    let tone: Vec<f32> = (0..22_050).flat_map(|i| { let v = 0.5 * (std::f32::consts::TAU * 100.0 * i as f32 / 22_050.0).sin(); [v, v] }).collect();
    let run = |block: usize| {
        let mut d = Dsp::default();
        d.set_rate(22_050);
        d.set_parametric(Some(eq.clone()));
        let mut out = tone.clone();
        out.chunks_mut(block * 2).for_each(|c| d.process(c));
        out
    };
    let (whole, blocks) = (run(22_050), run(512));
    let diff = whole.iter().zip(&blocks).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
    assert!(diff < 1e-4, "{diff}");
}
