//! On-device sonic analysis: tempo, key, energy and brightness from 45 s of the song's middle, with plain DSP
//! (no trained model). [`distance`] compares two songs for "sounds like" radio and Sonic Adventure.

use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Features {
    /// Beats per minute (60–200).
    pub bpm: f32,
    /// 0–11: C major … B major; 12–23: C minor … B minor.
    pub key: u8,
    /// Loudness, RMS in dBFS.
    pub energy: f32,
    /// Spectral centroid in Hz: low = dark/warm, high = bright.
    pub bright: f32,
}

const N: usize = 2048;
const HOP: usize = 512;
const SECONDS: u64 = 45;

pub const KEY_NAMES: [&str; 24] = [
    "C", "C♯", "D", "E♭", "E", "F", "F♯", "G", "A♭", "A", "B♭", "B", "Cm", "C♯m", "Dm", "E♭m", "Em", "Fm", "F♯m", "Gm", "G♯m", "Am", "B♭m",
    "Bm",
];

/// Decodes the middle 45 s of a song and measures it. None: too short or unreadable.
pub fn analyze(path: &Path) -> Option<Features> {
    let mut d = crate::decode::Decoder::open(path).ok()?;
    let rate = d.rate;
    let len_ms = d.frames.map_or(0, |f| f * 1000 / rate.max(1) as u64);
    if len_ms > (SECONDS + 10) * 1000 {
        d.seek(len_ms / 2 - SECONDS * 500).ok()?;
    }
    let want = (SECONDS * rate as u64) as usize;
    let mut mono = Vec::with_capacity(want);
    while mono.len() < want {
        let Some(b) = d.next() else { break };
        mono.extend(b.chunks_exact(2).map(|s| (s[0] + s[1]) * 0.5));
    }
    analyze_samples(&mono, rate)
}

/// The measurements of mono samples at `rate`.
pub fn analyze_samples(x: &[f32], rate: u32) -> Option<Features> {
    if x.len() < rate as usize * 8 {
        return None;
    }
    let window: Vec<f32> = (0..N).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / N as f32).cos()).collect();
    let bin_hz = rate as f32 / N as f32;
    // each bin's pitch class, for 55 Hz–5 kHz
    let pc: Vec<Option<usize>> = (0..N / 2)
        .map(|k| {
            let f = k as f32 * bin_hz;
            (55.0..5000.0).contains(&f).then(|| ((12.0 * (f / 440.0).log2() + 69.0).round() as i32).rem_euclid(12) as usize)
        })
        .collect();
    let mut chroma = [0f64; 12];
    let (mut flux, mut prev) = (Vec::new(), vec![0f32; N / 2]);
    let (mut c_num, mut c_den) = (0f64, 0f64);
    let mut buf = vec![(0f32, 0f32); N];
    for frame in x.windows(N).step_by(HOP) {
        for (b, (s, w)) in buf.iter_mut().zip(frame.iter().zip(&window)) {
            *b = (s * w, 0.0);
        }
        fft(&mut buf);
        let mut f = 0f32;
        for k in 1..N / 2 {
            let mag = (buf[k].0 * buf[k].0 + buf[k].1 * buf[k].1).sqrt();
            let lm = (1.0 + 100.0 * mag).ln();
            f += (lm - prev[k]).max(0.0);
            prev[k] = lm;
            if let Some(p) = pc[k] {
                chroma[p] += mag as f64;
            }
            c_num += (k as f32 * bin_hz * mag) as f64;
            c_den += mag as f64;
        }
        flux.push(f);
    }
    let fps = rate as f32 / HOP as f32;
    let rms = (x.iter().map(|v| (v * v) as f64).sum::<f64>() / x.len() as f64).sqrt();
    Some(Features {
        bpm: tempo(&flux, fps),
        key: key_of(&chroma),
        energy: (20.0 * rms.max(1e-9).log10()) as f32,
        bright: (c_num / c_den.max(1e-9)) as f32,
    })
}

/// Onsets: the flux where it stands out from its moving average.
fn onsets(flux: &[f32]) -> Vec<f32> {
    let w = 8;
    (0..flux.len())
        .map(|i| {
            let (a, b) = (i.saturating_sub(w), (i + w + 1).min(flux.len()));
            (flux[i] - flux[a..b].iter().sum::<f32>() / (b - a) as f32).max(0.0)
        })
        .collect()
}

/// Spectral flux of mono samples: 1024-sample windows, one value per `hop` samples.
fn flux(x: &[f32], hop: usize) -> Vec<f32> {
    const M: usize = 1024;
    let window: Vec<f32> = (0..M).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / M as f32).cos()).collect();
    let (mut buf, mut prev) = (vec![(0f32, 0f32); M], vec![0f32; M / 2]);
    x.windows(M)
        .step_by(hop)
        .map(|frame| {
            for (b, (s, w)) in buf.iter_mut().zip(frame.iter().zip(&window)) {
                *b = (s * w, 0.0);
            }
            fft(&mut buf);
            let mut f = 0f32;
            for k in 1..M / 2 {
                let lm = (1.0 + 100.0 * (buf[k].0 * buf[k].0 + buf[k].1 * buf[k].1).sqrt()).ln();
                f += (lm - prev[k]).max(0.0);
                prev[k] = lm;
            }
            f
        })
        .collect()
}

/// Beat-matched crossfades (#185): how many frames to drop from the start of `incoming` so its beats land on the
/// outgoing `tail`'s beats through the fade. Both are stereo-interleaved at `rate`. None when either is under 4 s,
/// their tempos differ by more than 4 % (half and double time count as the same), or no beat stands out.
pub fn beat_offset(tail: &[f32], incoming: &[f32], rate: u32) -> Option<usize> {
    let hop = (rate as usize / 100).max(1); // 10 ms steps
    let mono = |s: &[f32]| s.chunks_exact(2).map(|c| (c[0] + c[1]) * 0.5).collect::<Vec<f32>>();
    let (a, b) = (mono(tail), mono(incoming));
    if a.len().min(b.len()) < rate as usize * 4 {
        return None;
    }
    let fps = rate as f32 / hop as f32;
    let (fa, fb) = (flux(&a, hop), flux(&b, hop));
    let (ta, tb) = (tempo(&fa, fps), tempo(&fb, fps));
    if [1.0f32, 2.0, 0.5].iter().map(|r| (ta * r / tb).ln().abs()).fold(f32::MAX, f32::min) > 1.04f32.ln() {
        return None;
    }
    let (oa, ob) = (onsets(&fa), onsets(&fb));
    // one beat of the slower reading, so a double-time reading can't land the beat on an off-beat
    let period = ((60.0 * fps / ta.min(tb)).round() as usize).min(ob.len() / 2);
    let score = |s: usize| {
        let n = oa.len().min(ob.len() - s);
        oa.iter().zip(&ob[s..]).map(|(x, y)| x * y).sum::<f32>() / n.max(1) as f32
    };
    let scores: Vec<f32> = (0..period.max(1)).map(score).collect();
    let mean = scores.iter().sum::<f32>() / scores.len() as f32;
    let (best, &top) = scores.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1))?;
    (top > mean * 1.2).then_some(best * hop)
}

/// The tempo from the onset envelope: its autocorrelation, leaning toward 120 BPM to pick the likely octave.
fn tempo(flux: &[f32], fps: f32) -> f32 {
    let o = onsets(flux);
    let ac = |lag: usize| o.iter().zip(&o[lag..]).map(|(a, b)| a * b).sum::<f32>() / (o.len() - lag) as f32;
    let (lo, hi) = ((60.0 * fps / 200.0) as usize, (60.0 * fps / 60.0).ceil() as usize);
    let score = |lag: usize| {
        let bpm = 60.0 * fps / lag as f32;
        ac(lag) * (-0.5 * ((bpm / 120.0).log2() / 0.9).powi(2)).exp()
    };
    let best = (lo..=hi.min(o.len() / 2)).max_by(|&a, &b| score(a).total_cmp(&score(b))).unwrap_or(lo);
    // between frames: a parabola through the peak and its neighbours
    let (l, c, r) = (ac(best.saturating_sub(1).max(1)), ac(best), ac(best + 1));
    let shift = if l - 2.0 * c + r < 0.0 { (0.5 * (l - r) / (l - 2.0 * c + r)).clamp(-0.5, 0.5) } else { 0.0 };
    60.0 * fps / (best as f32 + shift)
}

/// The key whose Krumhansl–Kessler profile best matches the chroma.
fn key_of(chroma: &[f64; 12]) -> u8 {
    const MAJOR: [f64; 12] = [6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88];
    const MINOR: [f64; 12] = [6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17];
    let corr = |p: &[f64; 12], root: usize| {
        let (mx, mp) = (chroma.iter().sum::<f64>() / 12.0, p.iter().sum::<f64>() / 12.0);
        let (mut n, mut dx, mut dp) = (0.0, 0.0, 0.0);
        for i in 0..12 {
            let (a, b) = (chroma[(i + root) % 12] - mx, p[i] - mp);
            n += a * b;
            dx += a * a;
            dp += b * b;
        }
        n / (dx * dp).sqrt().max(1e-12)
    };
    (0..24).max_by(|&a, &b| {
        let s = |k: usize| if k < 12 { corr(&MAJOR, k) } else { corr(&MINOR, k - 12) };
        s(a).total_cmp(&s(b))
    })
    .unwrap_or(0) as u8
}

/// How different two songs sound: 0 = alike; about 1 per "noticeable step" in tempo, key, loudness or tone.
pub fn distance(a: &Features, b: &Features) -> f32 {
    // half or double tempo mixes fine
    let t = [1.0f32, 2.0, 0.5].iter().map(|r| (a.bpm * r / b.bpm).ln().abs()).fold(f32::MAX, f32::min) / 1.08f32.ln();
    // keys on the circle of fifths; a minor key sits with its relative major
    let pos = |k: u8| if k < 12 { (k as i32 * 7) % 12 } else { ((k as i32 - 12 + 3) * 7) % 12 };
    let steps = (pos(a.key) - pos(b.key)).rem_euclid(12);
    let k = steps.min(12 - steps) as f32 / 2.0 + if (a.key < 12) != (b.key < 12) { 0.25 } else { 0.0 };
    let e = (a.energy - b.energy) / 4.0;
    let br = (a.bright.max(1.0) / b.bright.max(1.0)).ln() / 1.3f32.ln();
    (t * t + k * k + e * e + br * br).sqrt()
}

/// In-place radix-2 FFT of (re, im) pairs; the length is a power of two.
pub(crate) fn fft(a: &mut [(f32, f32)]) {
    let n = a.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            a.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -std::f32::consts::TAU / len as f32;
        let turns: Vec<(f32, f32)> = (0..len / 2).map(|k| (ang * k as f32).sin_cos()).collect();
        for start in (0..n).step_by(len) {
            for (k, &(s, c)) in turns.iter().enumerate() {
                let (u, v) = (a[start + k], a[start + k + len / 2]);
                let t = (v.0 * c - v.1 * s, v.0 * s + v.1 * c);
                a[start + k] = (u.0 + t.0, u.1 + t.1);
                a[start + k + len / 2] = (u.0 - t.0, u.1 - t.1);
            }
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 22_050;

    /// A chord (MIDI notes) with a short decaying click on every beat.
    fn song(bpm: f32, notes: &[i32], level: f32) -> Vec<f32> {
        let beat = (60.0 / bpm * RATE as f32) as usize;
        (0..RATE as usize * 20)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                let chord: f32 = notes.iter().map(|&m| (std::f32::consts::TAU * 440.0 * 2f32.powf((m - 69) as f32 / 12.0) * t).sin()).sum::<f32>();
                let click = (-((i % beat) as f32) / 200.0).exp() * ((i * 7919 % 1000) as f32 / 500.0 - 1.0);
                level * (0.15 * chord / notes.len() as f32 + 0.6 * click)
            })
            .collect()
    }

    #[test]
    fn fft_finds_a_pure_tone() {
        let mut a: Vec<(f32, f32)> = (0..64).map(|i| ((std::f32::consts::TAU * 5.0 * i as f32 / 64.0).cos(), 0.0)).collect();
        fft(&mut a);
        let peak = (0..32).max_by(|&x, &y| a[x].0.hypot(a[x].1).total_cmp(&a[y].0.hypot(a[y].1))).unwrap();
        assert_eq!(peak, 5);
    }

    #[test]
    fn beat_offset_lines_up_the_beats() {
        let stereo = |m: &[f32]| m.iter().flat_map(|&s| [s, s]).collect::<Vec<f32>>();
        // 120 BPM (a beat every 11025 samples); the incoming song's beats sit 0.2 s (4410 samples) later
        let tail = stereo(&song(120.0, &[60, 64, 67], 1.0)[..RATE as usize * 8]);
        let mut late = vec![0.0; 4410];
        late.extend(song(120.0, &[57, 60, 64], 1.0));
        let d = beat_offset(&tail, &stereo(&late), RATE).unwrap();
        assert!(d.abs_diff(4410) <= 300, "{d}");
        // clearly different tempos: left alone
        assert_eq!(beat_offset(&tail, &stereo(&song(90.0, &[57, 60, 64], 1.0)), RATE), None);
    }

    #[test]
    fn tempo_key_and_loudness_come_out() {
        // C major triad (C4 E4 G4) at 128 BPM
        let f = analyze_samples(&song(128.0, &[60, 64, 67, 72], 1.0), RATE).unwrap();
        assert!((f.bpm - 128.0).abs() < 2.0, "{f:?}");
        assert_eq!(KEY_NAMES[f.key as usize], "C", "{f:?}");
        // A minor triad (A3 C4 E4), 95 BPM, quieter
        let g = analyze_samples(&song(95.0, &[57, 60, 64, 69], 0.3), RATE).unwrap();
        assert!((g.bpm - 95.0).abs() < 2.0, "{g:?}");
        assert_eq!(KEY_NAMES[g.key as usize], "Am", "{g:?}");
        assert!(f.energy - g.energy > 8.0, "{f:?} {g:?}");
    }

    #[test]
    fn distance_folds_tempo_octaves_and_relative_keys() {
        let a = Features { bpm: 120.0, key: 0, energy: -14.0, bright: 2000.0 };
        assert_eq!(distance(&a, &a), 0.0);
        let half_time = Features { bpm: 60.0, ..a };
        assert!(distance(&a, &half_time) < 0.01);
        // A minor is C major's relative: closer than F♯ major, the far side of the circle
        let am = Features { key: 21, ..a };
        let fs = Features { key: 6, ..a };
        assert!(distance(&a, &am) < 0.5 && distance(&a, &fs) >= 3.0, "{} {}", distance(&a, &am), distance(&a, &fs));
    }
}
