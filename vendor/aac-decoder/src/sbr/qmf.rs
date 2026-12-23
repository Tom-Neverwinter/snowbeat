// Copyright (c) 2026 StayBlue
// SPDX-License-Identifier: MIT

//! The QMF banks of SBR (ISO/IEC 14496-3, 4.6.18.4): the analysis bank of
//! 32 subbands, which splits the core's output (Figure 4.42); and the
//! synthesis banks of 64 subbands (Figure 4.43), and of 32 for the
//! downsampled SBR tool (Figure 4.44), which make the output of the
//! subband samples.

use std::f64::consts::PI;
use std::ops::{Add, AddAssign, Mul, Sub};

use super::tables::QMF_WINDOW;
use crate::lanes::D2;

/// A complex subband sample.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Complex {
    pub re: f64,
    pub im: f64,
}

impl Complex {
    pub const ZERO: Self = Self { re: 0.0, im: 0.0 };

    pub const fn new(re: f64, im: f64) -> Self {
        Self { re, im }
    }

    /// `exp(i theta)`.
    pub fn cis(theta: f64) -> Self {
        let (im, re) = theta.sin_cos();
        Self { re, im }
    }

    /// `X*`.
    pub fn conj(self) -> Self {
        Self::new(self.re, -self.im)
    }

    /// `|X|^2`.
    pub fn norm_sqr(self) -> f64 {
        self.re * self.re + self.im * self.im
    }

    pub fn scale(self, x: f64) -> Self {
        Self::new(self.re * x, self.im * x)
    }
}

impl Add for Complex {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Self::new(self.re + other.re, self.im + other.im)
    }
}

impl AddAssign for Complex {
    fn add_assign(&mut self, other: Self) {
        *self = *self + other;
    }
}

impl Sub for Complex {
    type Output = Self;
    fn sub(self, other: Self) -> Self {
        Self::new(self.re - other.re, self.im - other.im)
    }
}

impl Mul for Complex {
    type Output = Self;
    fn mul(self, other: Self) -> Self {
        Self::new(
            self.re * other.re - self.im * other.im,
            self.re * other.im + self.im * other.re,
        )
    }
}

/// The subbands of the analysis bank, and of each QMF subsample of core
/// output.
pub const ANALYSIS_BANDS: usize = 32;

/// The subbands of the synthesis bank.
pub const SYNTHESIS_BANDS: usize = 64;

/// The QMF subsamples the banks work out at once.
const ROWS: usize = 8;
/// As many pairs.
const PAIRS: usize = ROWS / 2;

/// `ROWS` values as pairs.
#[inline(always)]
fn pairs(x: &[f64; ROWS]) -> [D2; PAIRS] {
    std::array::from_fn(|l| D2::load(x, 2 * l))
}

/// And back.
#[inline(always)]
fn apart(x: [D2; PAIRS]) -> [f64; ROWS] {
    let mut values = [0.0; ROWS];
    for (l, x) in x.into_iter().enumerate() {
        x.store(&mut values, 2 * l);
    }
    values
}

/// The analysis bank of Figure 4.42: from 32 samples of core output, 32
/// complex subband samples, of `M(k,n) = 2 exp(i pi (k + 0.5)(2n - 0.5) /
/// 64)`.
#[derive(Clone, Debug)]
pub struct Analysis {
    /// `x`, the latest 320 samples, the newest first.
    x: [f64; 320],
}

impl Default for Analysis {
    fn default() -> Self {
        Self { x: [0.0; 320] }
    }
}

/// `M(k, n)` of the analysis bank, by `k` and `n`.
fn analysis_matrix() -> &'static [[Complex; 64]; ANALYSIS_BANDS] {
    use std::sync::OnceLock;
    static MATRIX: OnceLock<Box<[[Complex; 64]; ANALYSIS_BANDS]>> = OnceLock::new();
    MATRIX.get_or_init(|| {
        let mut m = Box::new([[Complex::ZERO; 64]; ANALYSIS_BANDS]);
        for (k, row) in m.iter_mut().enumerate() {
            for (n, m) in row.iter_mut().enumerate() {
                let theta = PI / 64.0 * (k as f64 + 0.5) * (2.0 * n as f64 - 0.5);
                *m = Complex::cis(theta).scale(2.0);
            }
        }
        m
    })
}

impl Analysis {
    /// Whether the samples the bank keeps are within `limit` of zero.
    pub fn within(&self, limit: f64) -> bool {
        self.x.iter().all(|x| x.abs() <= limit)
    }

    /// The subband samples `W[k][l]` of the QMF subsamples of `input`, 32
    /// samples of core output each, the oldest first, into `out`.
    //
    // Snowbeat patch: `ROWS` subsamples at once, so that the matrix, larger than a phone's fastest memory, is read once for
    // all of them. Each value is the sum of the same products in the same order as before.
    pub fn analyze(&mut self, input: &[f64], out: &mut [[Complex; ANALYSIS_BANDS]]) {
        debug_assert_eq!(input.len(), ANALYSIS_BANDS * out.len());
        let matrix = analysis_matrix();
        for (input, out) in input.chunks(ANALYSIS_BANDS * ROWS).zip(out.chunks_mut(ROWS)) {
            // The samples, the newest first: those of `x` after the input's.
            let mut x = [0.0; ANALYSIS_BANDS * ROWS + 320];
            for (x, &sample) in x[..input.len()].iter_mut().rev().zip(input) {
                *x = sample;
            }
            x[input.len()..][..320].copy_from_slice(&self.x);
            // z[n] = x[n] c[2n]; u[n] = z[n] + z[n + 64] + ... + z[n + 256].
            let mut u = [[0.0; ROWS]; 64];
            for l in 0..out.len() {
                let x = &x[ANALYSIS_BANDS * (out.len() - 1 - l)..][..320];
                for (n, u) in u.iter_mut().enumerate() {
                    for j in 0..5 {
                        u[l] += x[n + 64 * j] * QMF_WINDOW[2 * (n + 64 * j)];
                    }
                }
            }
            for (k, row) in matrix.iter().enumerate() {
                let (mut re, mut im) = (pairs(&[0.0; ROWS]), pairs(&[0.0; ROWS]));
                for (u, m) in u.iter().zip(row) {
                    let u = pairs(u);
                    for l in 0..PAIRS {
                        re[l] = re[l] + u[l] * m.re;
                        im[l] = im[l] + u[l] * m.im;
                    }
                }
                let (re, im) = (apart(re), apart(im));
                for (l, out) in out.iter_mut().enumerate() {
                    out[k] = Complex::new(re[l], im[l]);
                }
            }
            self.x.copy_from_slice(&x[..320]);
        }
    }
}

/// The synthesis bank of Figure 4.43, of `bands` 64, or of the downsampled
/// bank of Figure 4.44, of `bands` 32: from a QMF subsample's `bands`
/// complex subband samples, `bands` output samples.
#[derive(Clone, Debug)]
pub struct Synthesis {
    /// `v`, of `20 bands` samples, the newest first.
    v: Vec<f64>,
    bands: usize,
}

/// The real and imaginary parts of the synthesis bank's `N(k, n)`, by `n`
/// and `k`: `exp(i pi (k + 0.5)(2n - 255) / 128) / 64` for 64 bands,
/// `exp(i pi (k + 0.5)(2n - 127.5) / 64) / 64` for 32.
fn synthesis_matrix(bands: usize) -> &'static [(Vec<f64>, Vec<f64>)] {
    use std::sync::OnceLock;
    type Matrix = Vec<(Vec<f64>, Vec<f64>)>;
    static MATRICES: [OnceLock<Matrix>; 2] = [OnceLock::new(), OnceLock::new()];
    let full = bands == SYNTHESIS_BANDS;
    MATRICES[usize::from(full)].get_or_init(|| {
        let b = bands as f64;
        let offset = if full { 255.0 } else { 127.5 };
        (0..2 * bands)
            .map(|n| {
                (0..bands)
                    .map(|k| {
                        let theta = PI / (2.0 * b) * (k as f64 + 0.5) * (2.0 * n as f64 - offset);
                        let c = Complex::cis(theta);
                        (c.re / 64.0, c.im / 64.0)
                    })
                    .unzip()
            })
            .collect()
    })
}

impl Synthesis {
    /// A bank of `bands` subbands, 64 or 32.
    pub fn new(bands: usize) -> Self {
        debug_assert!(bands == SYNTHESIS_BANDS || bands == ANALYSIS_BANDS);
        Self {
            v: vec![0.0; 20 * bands],
            bands,
        }
    }

    /// Whether the samples the bank keeps are within `limit` of zero.
    pub fn within(&self, limit: f64) -> bool {
        self.v.iter().all(|v| v.abs() <= limit)
    }

    /// The subbands of the bank.
    pub fn bands(&self) -> usize {
        self.bands
    }

    /// Writes the output samples of the QMF subsamples `x`, the subband
    /// samples `X[k][l]` of the bank's subbands, to `out`.
    //
    // Snowbeat patch: `ROWS` subsamples at once, see `analyze`.
    pub fn synthesize(&mut self, x: &[[Complex; SYNTHESIS_BANDS]], out: &mut [f64]) {
        let bands = self.bands;
        debug_assert!(out.len() == bands * x.len());
        let matrix = synthesis_matrix(bands);
        // The window is c for 64 bands, every other coefficient of it for 32.
        let step = SYNTHESIS_BANDS / bands;
        let window: [f64; 10 * SYNTHESIS_BANDS] = std::array::from_fn(|n| QMF_WINDOW.get(step * n).copied().unwrap_or(0.0));
        for (x, out) in x.chunks(ROWS).zip(out.chunks_mut(bands * ROWS)) {
            // The subbands above the last that isn't silent add nothing.
            let sounds = |k: usize| x.iter().any(|x| x[k].re != 0.0 || x[k].im != 0.0);
            let top = (0..bands).rev().find(|&k| sounds(k)).map_or(0, |k| k + 1);
            let (mut re, mut im) = ([[0.0; ROWS]; SYNTHESIS_BANDS], [[0.0; ROWS]; SYNTHESIS_BANDS]);
            for (l, x) in x.iter().enumerate() {
                for k in 0..top {
                    (re[k][l], im[k][l]) = (x[k].re, x[k].im);
                }
            }
            // `v` of each subsample, the newest first: its own 2 `bands`, then those of the ones before.
            let mut v = [0.0; (2 * ROWS + 18) * SYNTHESIS_BANDS];
            let new = 2 * bands * x.len();
            v[new..new + 18 * bands].copy_from_slice(&self.v[..18 * bands]);
            // v[n] = sum over k of Re(X[k] N(k, n)).
            for (n, (n_re, n_im)) in matrix.iter().enumerate() {
                let mut sum = pairs(&[0.0; ROWS]);
                let parts = re[..top].iter().zip(&im[..top]);
                for ((re, im), (&n_re, &n_im)) in parts.zip(n_re.iter().zip(n_im)) {
                    let (re, im) = (pairs(re), pairs(im));
                    for l in 0..PAIRS {
                        sum[l] = sum[l] + (re[l] * n_re - im[l] * n_im);
                    }
                }
                for (l, &sum) in apart(sum)[..x.len()].iter().enumerate() {
                    v[2 * bands * (x.len() - 1 - l) + n] = sum;
                }
            }
            // g from v, w = g c, and each output sample the sum of 10 of w.
            for (l, out) in out.chunks_exact_mut(bands).enumerate() {
                let v = &v[2 * bands * (x.len() - 1 - l)..][..20 * bands];
                for k in (0..bands).step_by(ROWS) {
                    let mut sum = pairs(&[0.0; ROWS]);
                    for n in 0..5 {
                        for (g, c) in [(4 * n, 2 * n), (4 * n + 3, 2 * n + 1)] {
                            let (v, c) = (&v[bands * g + k..][..ROWS], &window[bands * c + k..][..ROWS]);
                            for l in 0..PAIRS {
                                sum[l] = sum[l] + D2::load(v, 2 * l) * D2::load(c, 2 * l);
                            }
                        }
                    }
                    out[k..k + ROWS].copy_from_slice(&apart(sum));
                }
            }
            self.v.copy_from_slice(&v[..20 * bands]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Upsamples `input` by the analysis bank and a synthesis bank of
    /// `bands`, the subbands above the analysis bank's silent.
    fn through(input: &[f64], bands: usize) -> Vec<f64> {
        let mut analysis = Analysis::default();
        let mut synthesis = Synthesis::new(bands);
        let mut output = Vec::new();
        for chunk in input.chunks_exact(32) {
            let mut w = [[Complex::ZERO; 32]; 1];
            analysis.analyze(chunk, &mut w);
            let mut x = [[Complex::ZERO; 64]; 1];
            x[0][..32].copy_from_slice(&w[0]);
            let mut out = vec![0.0; bands];
            synthesis.synthesize(&x, &mut out);
            output.extend(out);
        }
        output
    }

    /// The banks pass a tone below the core's Nyquist frequency at its
    /// amplitude, delayed by 578 samples at twice the rate, and by 289 at
    /// the same rate through the downsampled bank.
    #[test]
    fn the_banks_pass_a_tone_delayed() {
        let tone = |n: f64, period: f64| (2.0 * PI * n / period).sin();
        let input: Vec<f64> = (0..4096).map(|n| tone(n as f64, 37.0)).collect();
        // At twice the rate, the tone's period is twice as long.
        for (bands, period, delay) in [(64, 74.0, 578.0), (32, 37.0, 289.0)] {
            let output = through(&input, bands);
            let worst = (1500..output.len())
                .map(|n| (output[n] - tone(n as f64 - delay, period)).abs())
                .fold(0.0, f64::max);
            // The banks reconstruct nearly perfectly, to within a ripple.
            assert!(worst < 2e-3, "{bands} bands: {worst}");
        }
        // An impulse comes out where the delay puts it.
        let mut impulse = vec![0.0; 2048];
        impulse[1000] = 1.0;
        let output = through(&impulse, 64);
        assert!((output[2578] - 1.0).abs() < 1e-4);
        let output = through(&impulse, 32);
        assert!((output[1289] - 1.0).abs() < 1e-4);
    }
}
