//! Snowbeat patch: four `f32` side by side. The transforms are written once for [`Lanes`] and run on one sub-band (or
//! sample block) at a time, or on four at once, with the same operations in the same order, so with the same result.

use std::ops::{Add, Mul, Neg, Sub};

/// What the transforms need of a number: an `f32`, or four of them.
pub trait Lanes: Copy + Add<Output = Self> + Sub<Output = Self> + Mul<f32, Output = Self> + Neg<Output = Self> {
    const ZERO: Self;
}

impl Lanes for f32 {
    const ZERO: f32 = 0.0;
}

#[cfg(target_arch = "aarch64")]
mod imp {
    use std::arch::aarch64::*;

    #[derive(Copy, Clone)]
    pub struct F4(float32x4_t);

    // SAFETY, for all of these: NEON is part of every aarch64 CPU, and loads and stores go through arrays of four
    impl F4 {
        // SAFETY: both are 16 bytes, and all zeros is 0.0
        pub const ZERO: F4 = F4(unsafe { std::mem::transmute([0f32; 4]) });
        #[inline(always)]
        pub fn load(x: &[f32; 4]) -> F4 {
            F4(unsafe { vld1q_f32(x.as_ptr()) })
        }
        #[inline(always)]
        pub fn store(self, x: &mut [f32; 4]) {
            unsafe { vst1q_f32(x.as_mut_ptr(), self.0) }
        }
        #[inline(always)]
        pub fn add(self, o: F4) -> F4 {
            F4(unsafe { vaddq_f32(self.0, o.0) })
        }
        #[inline(always)]
        pub fn sub(self, o: F4) -> F4 {
            F4(unsafe { vsubq_f32(self.0, o.0) })
        }
        #[inline(always)]
        pub fn times(self, o: F4) -> F4 {
            F4(unsafe { vmulq_f32(self.0, o.0) })
        }
        #[inline(always)]
        pub fn scale(self, k: f32) -> F4 {
            F4(unsafe { vmulq_n_f32(self.0, k) })
        }
        #[inline(always)]
        pub fn neg(self) -> F4 {
            F4(unsafe { vnegq_f32(self.0) })
        }
        /// Rows to columns.
        #[inline(always)]
        pub fn transpose([a, b, c, d]: [F4; 4]) -> [F4; 4] {
            unsafe {
                let (p, q) = (vtrnq_f32(a.0, b.0), vtrnq_f32(c.0, d.0));
                let two = |x| vreinterpretq_f64_f32(x);
                let one = |x| F4(vreinterpretq_f32_f64(x));
                [
                    one(vtrn1q_f64(two(p.0), two(q.0))),
                    one(vtrn1q_f64(two(p.1), two(q.1))),
                    one(vtrn2q_f64(two(p.0), two(q.0))),
                    one(vtrn2q_f64(two(p.1), two(q.1))),
                ]
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::arch::x86_64::*;

    #[derive(Copy, Clone)]
    pub struct F4(__m128);

    // SAFETY, for all of these: SSE2 is part of every x86-64 CPU, and loads and stores go through arrays of four
    impl F4 {
        // SAFETY: both are 16 bytes, and all zeros is 0.0
        pub const ZERO: F4 = F4(unsafe { std::mem::transmute([0f32; 4]) });
        #[inline(always)]
        pub fn load(x: &[f32; 4]) -> F4 {
            F4(unsafe { _mm_loadu_ps(x.as_ptr()) })
        }
        #[inline(always)]
        pub fn store(self, x: &mut [f32; 4]) {
            unsafe { _mm_storeu_ps(x.as_mut_ptr(), self.0) }
        }
        #[inline(always)]
        pub fn add(self, o: F4) -> F4 {
            F4(unsafe { _mm_add_ps(self.0, o.0) })
        }
        #[inline(always)]
        pub fn sub(self, o: F4) -> F4 {
            F4(unsafe { _mm_sub_ps(self.0, o.0) })
        }
        #[inline(always)]
        pub fn times(self, o: F4) -> F4 {
            F4(unsafe { _mm_mul_ps(self.0, o.0) })
        }
        #[inline(always)]
        pub fn scale(self, k: f32) -> F4 {
            F4(unsafe { _mm_mul_ps(self.0, _mm_set1_ps(k)) })
        }
        #[inline(always)]
        pub fn neg(self) -> F4 {
            F4(unsafe { _mm_xor_ps(self.0, _mm_set1_ps(-0.0)) })
        }
        /// Rows to columns.
        #[inline(always)]
        pub fn transpose([a, b, c, d]: [F4; 4]) -> [F4; 4] {
            unsafe {
                let (p, q) = (_mm_unpacklo_ps(a.0, b.0), _mm_unpackhi_ps(a.0, b.0));
                let (r, s) = (_mm_unpacklo_ps(c.0, d.0), _mm_unpackhi_ps(c.0, d.0));
                [F4(_mm_movelh_ps(p, r)), F4(_mm_movehl_ps(r, p)), F4(_mm_movelh_ps(q, s)), F4(_mm_movehl_ps(s, q))]
            }
        }
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
mod imp {
    #[derive(Copy, Clone)]
    pub struct F4([f32; 4]);

    impl F4 {
        pub const ZERO: F4 = F4([0.0; 4]);
        pub fn load(x: &[f32; 4]) -> F4 {
            F4(*x)
        }
        pub fn store(self, x: &mut [f32; 4]) {
            *x = self.0;
        }
        pub fn add(self, o: F4) -> F4 {
            F4(std::array::from_fn(|i| self.0[i] + o.0[i]))
        }
        pub fn sub(self, o: F4) -> F4 {
            F4(std::array::from_fn(|i| self.0[i] - o.0[i]))
        }
        pub fn times(self, o: F4) -> F4 {
            F4(std::array::from_fn(|i| self.0[i] * o.0[i]))
        }
        pub fn scale(self, k: f32) -> F4 {
            F4(self.0.map(|x| x * k))
        }
        pub fn neg(self) -> F4 {
            F4(self.0.map(|x| -x))
        }
        /// Rows to columns.
        pub fn transpose(r: [F4; 4]) -> [F4; 4] {
            std::array::from_fn(|i| F4(std::array::from_fn(|j| r[j].0[i])))
        }
    }
}

pub use imp::F4;

impl Lanes for F4 {
    const ZERO: F4 = F4::ZERO;
}

impl Add for F4 {
    type Output = F4;
    #[inline(always)]
    fn add(self, o: F4) -> F4 {
        F4::add(self, o)
    }
}

impl Sub for F4 {
    type Output = F4;
    #[inline(always)]
    fn sub(self, o: F4) -> F4 {
        F4::sub(self, o)
    }
}

impl Mul<f32> for F4 {
    type Output = F4;
    #[inline(always)]
    fn mul(self, k: f32) -> F4 {
        F4::scale(self, k)
    }
}

impl Neg for F4 {
    type Output = F4;
    #[inline(always)]
    fn neg(self) -> F4 {
        F4::neg(self)
    }
}

/// Four samples of `x` from `at` on.
#[inline(always)]
pub fn four(x: &[f32], at: usize) -> F4 {
    let x: &[f32; 4] = x[at..at + 4].try_into().unwrap();
    F4::load(x)
}

/// Puts four samples into `x` from `at` on.
#[inline(always)]
pub fn put(x: &mut [f32], at: usize, v: F4) {
    let x: &mut [f32; 4] = (&mut x[at..at + 4]).try_into().unwrap();
    v.store(x);
}
