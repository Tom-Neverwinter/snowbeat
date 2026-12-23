//! Snowbeat patch: two `f64` side by side, on which the transforms do the same operations in the same order as on one
//! at a time, so with the same result.

use std::ops::{Add, Mul, Neg, Sub};

#[cfg(target_arch = "aarch64")]
mod imp {
    use std::arch::aarch64::*;

    pub type Two = float64x2_t;

    // SAFETY, for all of these: NEON is part of every aarch64 CPU, and loads and stores go through arrays of two
    #[inline(always)]
    pub fn load(x: &[f64; 2]) -> Two {
        unsafe { vld1q_f64(x.as_ptr()) }
    }
    #[inline(always)]
    pub fn store(v: Two, x: &mut [f64; 2]) {
        unsafe { vst1q_f64(x.as_mut_ptr(), v) }
    }
    #[inline(always)]
    pub fn add(a: Two, b: Two) -> Two {
        unsafe { vaddq_f64(a, b) }
    }
    #[inline(always)]
    pub fn sub(a: Two, b: Two) -> Two {
        unsafe { vsubq_f64(a, b) }
    }
    #[inline(always)]
    pub fn mul(a: Two, b: Two) -> Two {
        unsafe { vmulq_f64(a, b) }
    }
    #[inline(always)]
    pub fn scale(a: Two, k: f64) -> Two {
        unsafe { vmulq_n_f64(a, k) }
    }
    #[inline(always)]
    pub fn neg(a: Two) -> Two {
        unsafe { vnegq_f64(a) }
    }
    /// The first of `a` and of `b`, and the second of each.
    #[inline(always)]
    pub fn zip(a: Two, b: Two) -> (Two, Two) {
        unsafe { (vzip1q_f64(a, b), vzip2q_f64(a, b)) }
    }
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::arch::x86_64::*;

    pub type Two = __m128d;

    // SAFETY, for all of these: SSE2 is part of every x86-64 CPU, and loads and stores go through arrays of two
    #[inline(always)]
    pub fn load(x: &[f64; 2]) -> Two {
        unsafe { _mm_loadu_pd(x.as_ptr()) }
    }
    #[inline(always)]
    pub fn store(v: Two, x: &mut [f64; 2]) {
        unsafe { _mm_storeu_pd(x.as_mut_ptr(), v) }
    }
    #[inline(always)]
    pub fn add(a: Two, b: Two) -> Two {
        unsafe { _mm_add_pd(a, b) }
    }
    #[inline(always)]
    pub fn sub(a: Two, b: Two) -> Two {
        unsafe { _mm_sub_pd(a, b) }
    }
    #[inline(always)]
    pub fn mul(a: Two, b: Two) -> Two {
        unsafe { _mm_mul_pd(a, b) }
    }
    #[inline(always)]
    pub fn scale(a: Two, k: f64) -> Two {
        unsafe { _mm_mul_pd(a, _mm_set1_pd(k)) }
    }
    #[inline(always)]
    pub fn neg(a: Two) -> Two {
        unsafe { _mm_xor_pd(a, _mm_set1_pd(-0.0)) }
    }
    /// The first of `a` and of `b`, and the second of each.
    #[inline(always)]
    pub fn zip(a: Two, b: Two) -> (Two, Two) {
        unsafe { (_mm_unpacklo_pd(a, b), _mm_unpackhi_pd(a, b)) }
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
mod imp {
    pub type Two = [f64; 2];

    pub fn load(x: &[f64; 2]) -> Two {
        *x
    }
    pub fn store(v: Two, x: &mut [f64; 2]) {
        *x = v;
    }
    pub fn add(a: Two, b: Two) -> Two {
        [a[0] + b[0], a[1] + b[1]]
    }
    pub fn sub(a: Two, b: Two) -> Two {
        [a[0] - b[0], a[1] - b[1]]
    }
    pub fn mul(a: Two, b: Two) -> Two {
        [a[0] * b[0], a[1] * b[1]]
    }
    pub fn scale(a: Two, k: f64) -> Two {
        a.map(|a| a * k)
    }
    pub fn neg(a: Two) -> Two {
        a.map(|a| -a)
    }
    /// The first of `a` and of `b`, and the second of each.
    pub fn zip(a: Two, b: Two) -> (Two, Two) {
        ([a[0], b[0]], [a[1], b[1]])
    }
}

/// Two `f64` side by side.
#[derive(Clone, Copy)]
pub struct D2(imp::Two);

impl D2 {
    #[inline(always)]
    pub fn new(x: [f64; 2]) -> Self {
        Self(imp::load(&x))
    }

    /// The two values of `x` from `at` on.
    #[inline(always)]
    pub fn load(x: &[f64], at: usize) -> Self {
        Self(imp::load(x[at..at + 2].try_into().expect("two")))
    }

    /// Puts the two into `x` from `at` on.
    #[inline(always)]
    pub fn store(self, x: &mut [f64], at: usize) {
        imp::store(self.0, (&mut x[at..at + 2]).try_into().expect("two"));
    }

    /// The first of `self` and of `other`, and the second of each.
    #[inline(always)]
    pub fn zip(self, other: Self) -> (Self, Self) {
        let (a, b) = imp::zip(self.0, other.0);
        (Self(a), Self(b))
    }
}

impl Add for D2 {
    type Output = Self;
    #[inline(always)]
    fn add(self, other: Self) -> Self {
        Self(imp::add(self.0, other.0))
    }
}

impl Sub for D2 {
    type Output = Self;
    #[inline(always)]
    fn sub(self, other: Self) -> Self {
        Self(imp::sub(self.0, other.0))
    }
}

impl Mul for D2 {
    type Output = Self;
    #[inline(always)]
    fn mul(self, other: Self) -> Self {
        Self(imp::mul(self.0, other.0))
    }
}

impl Mul<f64> for D2 {
    type Output = Self;
    #[inline(always)]
    fn mul(self, k: f64) -> Self {
        Self(imp::scale(self.0, k))
    }
}

impl Neg for D2 {
    type Output = Self;
    #[inline(always)]
    fn neg(self) -> Self {
        Self(imp::neg(self.0))
    }
}
