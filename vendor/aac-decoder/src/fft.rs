// Copyright (c) 2026 StayBlue
// SPDX-License-Identifier: MIT

//! The complex DFT through which the IMDCT is computed: an iterative
//! radix-2 decimation-in-time FFT, `X(k) = sum x(n) e^(-2 pi i k n / N)`,
//! without normalisation. Copied from chelys.

use std::f64::consts::PI;

use crate::lanes::D2;

/// A complex value, as its real and imaginary parts.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Complex(pub [f64; 2]);

/// Two complex values side by side: their real parts, and their imaginary parts.
#[derive(Clone, Copy)]
pub struct Two {
    pub re: D2,
    pub im: D2,
}

impl Two {
    #[inline(always)]
    pub fn load(x: &[Complex], at: usize) -> Self {
        let [a, b]: &[Complex; 2] = x[at..at + 2].try_into().expect("two");
        let (re, im) = D2::load(&a.0, 0).zip(D2::load(&b.0, 0));
        Self { re, im }
    }

    #[inline(always)]
    pub fn store(self, x: &mut [Complex], at: usize) {
        let [a, b]: &mut [Complex; 2] = (&mut x[at..at + 2]).try_into().expect("two");
        let (first, second) = self.re.zip(self.im);
        first.store(&mut a.0, 0);
        second.store(&mut b.0, 0);
    }

    #[inline(always)]
    pub fn times(self, other: Self) -> Self {
        Self {
            re: self.re * other.re - self.im * other.im,
            im: self.re * other.im + self.im * other.re,
        }
    }
}

/// `even + odd twiddle` and `even - odd twiddle`, of two butterflies.
#[inline(always)]
fn butterfly(even: Two, odd: Two, twiddle: Two) -> (Two, Two) {
    let odd = odd.times(twiddle);
    (
        Two { re: even.re + odd.re, im: even.im + odd.im },
        Two { re: even.re - odd.re, im: even.im - odd.im },
    )
}

#[derive(Debug)]
pub struct Fft {
    /// For each butterfly of span 2, the position whose value the bit
    /// reversal brings to its first input, `rev(2m)`; that of its second is
    /// `rev(2m + 1) = rev(2m) + N/2`.
    firsts: Vec<u32>,
    /// For each stage, from the butterflies of span 2 up, the twiddles
    /// `e^(-2 pi i k / (2 h))` of its `h` butterflies, one after the other.
    twiddles: Vec<Complex>,
}

impl Fft {
    /// # Panics
    ///
    /// If `size` is not a power of two of at least 2.
    pub fn new(size: usize) -> Self {
        assert!(
            size >= 2 && size.is_power_of_two(),
            "FFT size {size} is not a power of two of at least 2"
        );
        let twiddle = |k: usize| {
            let angle = -2.0 * PI * k as f64 / size as f64;
            Complex([angle.cos(), angle.sin()])
        };
        let bits = size.trailing_zeros();
        let firsts = (0..size / 2)
            .map(|m| ((2 * m).reverse_bits() >> (usize::BITS - bits)) as u32)
            .collect();
        let mut twiddles = Vec::with_capacity(size);
        let mut half = 1;
        while half < size {
            let stride = size / (2 * half);
            twiddles.extend((0..half).map(|k| twiddle(k * stride)));
            half *= 2;
        }
        Self { firsts, twiddles }
    }

    /// The transform of the values `input` into `x`.
    ///
    /// # Panics
    ///
    /// If they are not the size the transform was made for.
    pub fn transform(&self, input: &[Complex], x: &mut [Complex]) {
        let n = self.twiddles.len() + 1;
        assert_eq!((input.len(), x.len()), (n, n), "FFT input size");
        // The bit reversal, with the butterflies of span 2 taken as their
        // inputs are gathered. Their twiddle is 1, by which multiplying
        // changes nothing but at most the sign of a zero, and is left out.
        let (evens, odds) = input.split_at(n / 2);
        for (pair, &first) in x.chunks_exact_mut(2).zip(&self.firsts) {
            let first = first as usize;
            let (even, odd) = (D2::load(&evens[first].0, 0), D2::load(&odds[first].0, 0));
            (even + odd).store(&mut pair[0].0, 0);
            (even - odd).store(&mut pair[1].0, 0);
        }
        // Three stages at a time, of spans `2 h`, `4 h` and `8 h`, then two,
        // each value loaded and stored once for them: the same butterflies as
        // one stage after the other.
        // Snowbeat patch: two butterflies of each at once (`half` is always even here).
        let mut half = 2;
        while 8 * half <= n {
            let first = &self.twiddles[half - 1..][..half];
            let second = &self.twiddles[2 * half - 1..][..2 * half];
            let third = &self.twiddles[4 * half - 1..][..4 * half];
            for block in x.chunks_exact_mut(8 * half) {
                for k in (0..half).step_by(2) {
                    let e: [Two; 8] = std::array::from_fn(|j| Two::load(block, k + j * half));
                    let w = Two::load(first, k);
                    let (e0, e1) = butterfly(e[0], e[1], w);
                    let (e2, e3) = butterfly(e[2], e[3], w);
                    let (e4, e5) = butterfly(e[4], e[5], w);
                    let (e6, e7) = butterfly(e[6], e[7], w);
                    let (w, w1) = (Two::load(second, k), Two::load(second, half + k));
                    let (e0, e2) = butterfly(e0, e2, w);
                    let (e1, e3) = butterfly(e1, e3, w1);
                    let (e4, e6) = butterfly(e4, e6, w);
                    let (e5, e7) = butterfly(e5, e7, w1);
                    let (e0, e4) = butterfly(e0, e4, Two::load(third, k));
                    let (e1, e5) = butterfly(e1, e5, Two::load(third, half + k));
                    let (e2, e6) = butterfly(e2, e6, Two::load(third, 2 * half + k));
                    let (e3, e7) = butterfly(e3, e7, Two::load(third, 3 * half + k));
                    for (j, value) in [e0, e1, e2, e3, e4, e5, e6, e7].into_iter().enumerate() {
                        value.store(block, k + j * half);
                    }
                }
            }
            half *= 8;
        }
        while 4 * half <= n {
            let first = &self.twiddles[half - 1..][..half];
            let second = &self.twiddles[2 * half - 1..][..2 * half];
            for block in x.chunks_exact_mut(4 * half) {
                for k in (0..half).step_by(2) {
                    let e: [Two; 4] = std::array::from_fn(|j| Two::load(block, k + j * half));
                    let w = Two::load(first, k);
                    let (a, b) = butterfly(e[0], e[1], w);
                    let (c, d) = butterfly(e[2], e[3], w);
                    let (a, c) = butterfly(a, c, Two::load(second, k));
                    let (b, d) = butterfly(b, d, Two::load(second, half + k));
                    for (j, value) in [a, b, c, d].into_iter().enumerate() {
                        value.store(block, k + j * half);
                    }
                }
            }
            half *= 4;
        }
        while half < n {
            let twiddles = &self.twiddles[half - 1..][..half];
            for block in x.chunks_exact_mut(2 * half) {
                for k in (0..half).step_by(2) {
                    let (even, odd) = (Two::load(block, k), Two::load(block, half + k));
                    let (sum, difference) = butterfly(even, odd, Two::load(twiddles, k));
                    sum.store(block, k);
                    difference.store(block, half + k);
                }
            }
            half *= 2;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The transform of `x` in place.
    fn transform(fft: &Fft, x: &mut [Complex]) {
        let input = x.to_vec();
        fft.transform(&input, x);
    }

    #[test]
    fn matches_the_direct_dft() {
        for n in [2, 8, 256] {
            let input: Vec<Complex> = (0..n)
                .map(|t| Complex([((t * 7919) % 31) as f64 - 15.0, ((t * 104_729) % 17) as f64 - 8.0]))
                .collect();
            let mut fast = input.clone();
            transform(&Fft::new(n), &mut fast);
            for (k, fast) in fast.iter().enumerate() {
                let mut direct = [0.0; 2];
                for (t, Complex([re, im])) in input.iter().enumerate() {
                    let (sin, cos) = (-2.0 * PI * (k * t) as f64 / n as f64).sin_cos();
                    direct[0] += re * cos - im * sin;
                    direct[1] += re * sin + im * cos;
                }
                assert!((fast.0[0] - direct[0]).abs() < 1e-9, "n {n}, k {k}");
                assert!((fast.0[1] - direct[1]).abs() < 1e-9, "n {n}, k {k}");
            }
        }
    }
}
