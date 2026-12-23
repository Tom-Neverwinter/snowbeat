//! Sample-rate conversion, for the player's output and the converter.

/// Streaming stereo resampler: windowed-sinc (64 taps at the lower rate unless asked for more, Blackman window, 512 table phases
/// interpolated), low-passed below the lower Nyquist when going down so nothing folds back. Used to change a track's rate without reopening
/// the output (crossfades, gapless across a rate change) and for the pitch shift. Holds back half its taps in
/// lookahead, so the last ~0.7 ms of a stream stays inside.
pub struct StereoResampler {
    src_rate: u32,
    dst_rate: u32,
    /// Read position in `buf`, in input frames.
    pos: f64,
    /// Input frames looked at on each side of the output point.
    half: usize,
    /// Unconsumed input frames, starting with `half` frames of history.
    buf: Vec<[f32; 2]>,
    /// `PHASES + 1` rows of `2 * half` coefficients.
    table: Vec<f32>,
    /// Frames taken in and given out so far.
    fed: u64,
    given: u64,
}

const PHASES: usize = 512;

impl StereoResampler {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        // going down, the lower rate sets the filter's steepness, so it needs more input frames (96 to 44.1 kHz with 64
        // taps: 20 kHz 2.5 dB down, and false tones at -54 dB)
        let down = (src_rate as f64 / dst_rate.max(1) as f64).round().clamp(1.0, 8.0) as usize;
        Self::with_half(src_rate, dst_rate, 32 * down, 0.95)
    }

    /// `half`: input frames on each side (more = a steeper filter, more work); `edge`: the cutoff, as a fraction of
    /// the lower Nyquist.
    fn with_half(src_rate: u32, dst_rate: u32, half: usize, edge: f64) -> Self {
        let taps = half * 2;
        let (src_rate, dst_rate) = (src_rate.max(1), dst_rate.max(1));
        // cutoff as a fraction of the input's Nyquist
        let fc = (dst_rate as f64 / src_rate as f64).min(1.0) * edge;
        let mut table = vec![0f32; (PHASES + 1) * taps];
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let row = &mut table[p * taps..(p + 1) * taps];
            let mut sum = 0.0;
            for (k, c) in row.iter_mut().enumerate() {
                // tap k sits at input frame (k - half + 1); distance from the output point
                let x = k as f64 - (half - 1) as f64 - frac;
                let sinc = if x.abs() < 1e-9 { 1.0 } else { (std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * fc * x) };
                let w = (x / half as f64).clamp(-1.0, 1.0);
                let blackman = 0.42 + 0.5 * (std::f64::consts::PI * w).cos() + 0.08 * (2.0 * std::f64::consts::PI * w).cos();
                *c = (fc * sinc * blackman) as f32;
                sum += *c as f64;
            }
            // unity gain at DC for every phase
            row.iter_mut().for_each(|c| *c = (*c as f64 / sum) as f32);
        }
        Self { src_rate, dst_rate, half, pos: (half - 1) as f64, buf: vec![[0.0; 2]; half - 1], table, fed: 0, given: 0 }
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if self.src_rate == self.dst_rate {
            return input.to_vec();
        }
        self.buf.extend(input.as_chunks::<2>().0.iter().copied());
        self.fed += input.len() as u64 / 2;
        let (half, taps) = (self.half, self.half * 2);
        let step = self.src_rate as f64 / self.dst_rate as f64;
        let mut out = Vec::with_capacity(((input.len() / 2) as f64 / step) as usize * 2 + 4);
        // each output needs half - 1 frames before its position and half after
        while (self.pos as usize) + half < self.buf.len() {
            let base = self.pos as usize;
            let f = (self.pos - base as f64) * PHASES as f64;
            let (p, t) = (f as usize, (f - f.floor()) as f32);
            let (r0, r1) = (&self.table[p * taps..(p + 1) * taps], &self.table[(p + 1) * taps..(p + 2) * taps]);
            let frames = &self.buf[base + 1 - half..base + 1 + half];
            out.extend(weigh(r0, r1, t, frames));
            self.pos += step;
        }
        // keep only what later outputs can still reach
        let drop = (self.pos as usize).saturating_sub(half - 1).min(self.buf.len());
        self.buf.drain(..drop);
        self.pos -= drop as f64;
        self.given += out.len() as u64 / 2;
        out
    }

    /// What it still holds, at the end of a stream: with it, as long as what went in.
    pub fn finish(&mut self) -> Vec<f32> {
        let left = (self.fed * self.dst_rate as u64).div_ceil(self.src_rate as u64).saturating_sub(self.given);
        let mut out = self.process(&vec![0.0; (self.half + 1) * 2]);
        out.resize(left as usize * 2, 0.0);
        out
    }
}

/// The sum of `frames`, each times its coefficient: `t` of the way from `r0`'s to `r1`'s.
#[cfg(not(target_arch = "aarch64"))]
fn weigh(r0: &[f32], r1: &[f32], t: f32, frames: &[[f32; 2]]) -> [f32; 2] {
    r0.iter().zip(r1).zip(frames).fold([0.0; 2], |[l, r], ((c0, c1), fr)| {
        let c = c0 + (c1 - c0) * t;
        [l + fr[0] * c, r + fr[1] * c]
    })
}

/// The same, four frames at a time (`half` is a multiple of 4): the compiler may not reorder a float sum by itself.
#[cfg(target_arch = "aarch64")]
fn weigh(r0: &[f32], r1: &[f32], t: f32, frames: &[[f32; 2]]) -> [f32; 2] {
    use std::arch::aarch64::*;
    let blocks = r0.as_chunks::<4>().0.iter().zip(r1.as_chunks::<4>().0).zip(frames.as_chunks::<4>().0);
    // SAFETY: NEON is part of every aarch64 CPU; each load reads one array of exactly its size
    unsafe {
        let (mut l, mut r) = (vdupq_n_f32(0.0), vdupq_n_f32(0.0));
        for ((c0, c1), fr) in blocks {
            let (c0, c1) = (vld1q_f32(c0.as_ptr()), vld1q_f32(c1.as_ptr()));
            let c = vfmaq_n_f32(c0, vsubq_f32(c1, c0), t);
            let fr = vld2q_f32(fr.as_ptr().cast());
            l = vfmaq_f32(l, fr.0, c);
            r = vfmaq_f32(r, fr.1, c);
        }
        [vaddvq_f32(l), vaddvq_f32(r)]
    }
}

/// A whole song at another rate, same length and lined up: the resampler above with a long filter, flat to 20 kHz
/// from CD-rate songs.
pub fn resample_stereo(samples: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if src_rate == dst_rate || samples.is_empty() {
        return samples.to_vec();
    }
    // going down, the filter's steepness is set by the lower rate, so it needs more input frames
    let half = 96 * (src_rate as usize).div_ceil(dst_rate.max(1) as usize).clamp(1, 16);
    let mut rs = StereoResampler::with_half(src_rate, dst_rate, half, 0.965);
    let mut out = rs.process(samples);
    out.extend(rs.finish());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The level in dB of a tone at `hz` after resampling, and of everything that isn't that tone.
    fn tone(hz: f64, from: u32, to: u32) -> (f64, f64) {
        let w = 2.0 * std::f64::consts::PI * hz;
        let v: Vec<f32> = (0..from as usize).flat_map(|i| [(w * i as f64 / from as f64).sin() as f32 * 0.5; 2]).collect();
        let out = resample_stereo(&v, from, to);
        assert_eq!(out.len(), to as usize * 2);
        let mid: Vec<(f64, f64)> = (to as usize / 4..to as usize * 3 / 4).map(|i| (w * i as f64 / to as f64, out[i * 2] as f64)).collect();
        let n = mid.len() as f64;
        // against the tone itself, not a shifted one: a delay would show as error
        let g = mid.iter().map(|(p, y)| p.sin() * y).sum::<f64>() * 2.0 / n;
        let err = mid.iter().map(|(p, y)| (y - g * p.sin()).powi(2)).sum::<f64>() * 2.0 / n;
        (20.0 * (g.abs() / 0.5).log10(), 10.0 * (err / 0.25).max(1e-30).log10())
    }

    /// The player's own resampler, for songs crossfaded into at another rate: treble and cost (`--ignored --nocapture`).
    #[test]
    #[ignore]
    fn live_cost_and_treble() {
        for (half, edge) in [(16, 0.92), (24, 0.94), (32, 0.95)] {
            let mut levels = String::new();
            for hz in [15_000.0f64, 18_000.0, 20_000.0] {
                let w = 2.0 * std::f64::consts::PI * hz;
                let v: Vec<f32> = (0..44_100).flat_map(|i| [(w * i as f64 / 44_100.0).sin() as f32 * 0.5; 2]).collect();
                let out = StereoResampler::with_half(44_100, 48_000, half, edge).process(&v);
                let mid = &out[24_000..72_000];
                let rms = (mid.iter().map(|x| (*x as f64).powi(2)).sum::<f64>() / mid.len() as f64).sqrt();
                levels += &format!(" {hz} Hz {:.2} dB,", 20.0 * (rms * 2f64.sqrt() / 0.5).log10());
            }
            let v = vec![0.1f32; 44_100 * 20];
            let mut best = f64::MAX;
            for _ in 0..3 {
                let mut rs = StereoResampler::with_half(44_100, 48_000, half, edge);
                let t = std::time::Instant::now();
                v.chunks(2_304).for_each(|b| drop(std::hint::black_box(rs.process(b))));
                best = best.min(t.elapsed().as_nanos() as f64 / (v.len() / 2) as f64);
            }
            println!("half {half}:{levels} {best:.1} ns/frame");
        }
    }

    #[test]
    fn converting_keeps_the_top_end_and_adds_nothing() {
        for (hz, from, to) in [(1_000.0, 44_100, 48_000), (15_000.0, 44_100, 48_000), (20_000.0, 44_100, 48_000), (15_000.0, 96_000, 48_000), (20_000.0, 96_000, 44_100)] {
            let (level, rest) = tone(hz, from, to);
            println!("{hz} Hz, {from} to {to}: {level:.2} dB, the rest {rest:.0} dB");
            assert!(level.abs() < 0.1 && rest < -90.0);
        }
        // above what the new rate can hold: gone, not folded back into the music
        let (_, rest) = tone(30_000.0, 96_000, 48_000);
        println!("30 kHz, 96000 to 48000: {rest:.0} dB left");
        assert!(rest < -90.0);
    }
}
