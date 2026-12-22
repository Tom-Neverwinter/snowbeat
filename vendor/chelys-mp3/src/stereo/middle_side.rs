// Copyright (c) 2026 StayBlue
// SPDX-License-Identifier: MIT

//! MS stereo (Annex G.2 a) and b)): when to switch it on, the MS matrix,
//! the limitation of the side channel's bandwidth, and the allowed
//! distortion of the middle and side channels. The decoder's inverse is
//! clause 2.4.3.4.9.2.

use std::f64::consts::SQRT_2;

use crate::granule::{BlockType, GRANULE_LINES};
use crate::header::SamplingFrequency;
use crate::loops::approximate_log2;
use crate::scalefactor_bands::{self, Band};

/// The share by which MS stereo may take more bits than left/right stereo, by
/// the estimate of [`Estimate::prefers_middle_side`], and still be used,
/// where left/right stereo's noise is at its allowance.
const LEAST_EXTRA: f64 = 0.05;

/// How much that share rises with each doubling of the noise.
const EXTRA_PER_DOUBLING: f64 = 0.1;

/// The most it comes to.
const MOST_EXTRA: f64 = 0.2;

/// The steps [`noise_at`] takes.
const NOISE_STEPS: usize = 4;

/// Lines that share a step, as [`Estimate`] counts their bits.
struct Stretch {
    lines: f64,
    /// Their energy per line over the least allowed distortion of their
    /// channel.
    ratio: f64,
}

/// An estimate of the bits a frame takes in left/right and in MS stereo,
/// from which to choose between them.
#[derive(Default)]
pub struct Estimate {
    left_right: Vec<Stretch>,
    middle_side: Vec<Stretch>,
    /// The lines of each channel, added up.
    lines: usize,
    /// Whether one channel of a granule is silent and the other is not.
    one_alone: bool,
}

impl Estimate {
    /// Counts a granule of the frame: its left and right lines, in the
    /// order they are sent, with the allowed distortion of each of the
    /// scalefactor bands `bands`.
    pub fn add_granule(
        &mut self,
        [left, right]: [(&[f64; GRANULE_LINES], &[f64]); 2],
        bands: &[Band],
    ) {
        let least = |xmin: &[f64]| {
            (xmin.iter().copied())
                .filter(|&xmin| xmin > 0.0)
                .fold(f64::INFINITY, f64::min)
        };
        let (least_left, least_right) = (least(left.1), least(right.1));
        // Of both, as `distortion` allows the middle and side channels.
        let least_joint = least_left.min(least_right);
        let top = bands.iter().map(|band| band.end()).max().expect("bands");
        let stretches = (bands.iter().map(|band| band.start..band.end()))
            .chain(std::iter::once(top..GRANULE_LINES))
            .filter(|stretch| !stretch.is_empty());
        for stretch in stretches {
            let lines = stretch.len() as f64;
            let (mut l2, mut r2, mut lr) = (0.0, 0.0, 0.0);
            for (l, r) in left.0[stretch.clone()]
                .iter()
                .zip(&right.0[stretch.clone()])
            {
                l2 += l * l;
                r2 += r * r;
                lr += l * r;
            }
            let of = |energy: f64, least: f64| Stretch {
                lines,
                ratio: energy / lines / least,
            };
            self.left_right
                .extend([of(l2, least_left), of(r2, least_right)]);
            // The energies of the lines `matrix` gives. `limit_side` sends no
            // side lines above the bands, and MS stereo loses them: they count
            // as the bits it would take to keep them.
            let middle = (l2 + r2) / 2.0 + lr;
            let side = ((l2 + r2) / 2.0 - lr).max(0.0);
            self.middle_side
                .extend([of(middle, least_joint), of(side, least_joint)]);
        }
        let silent = |lines: &[f64; GRANULE_LINES]| lines.iter().all(|&x| x == 0.0);
        self.one_alone |= silent(left.0) != silent(right.0);
        self.lines += 2 * GRANULE_LINES;
    }

    /// Whether to code the frame in MS stereo (Annex G.2 a)), at a rate of
    /// `bits_per_line` for each channel, or at whatever rate its allowance
    /// takes if `None`.
    ///
    /// A channel's noise follows its global step, which the band allowed
    /// least noise decides, so each channel's noise is taken to be the same
    /// in every band, in proportion to its least allowed distortion. At
    /// noise `n`, a line of mean energy `e` then takes about
    /// `log2(1 + e / n) / 2` bits. Both are compared at the noise that
    /// left/right stereo has with the frame's bits, or at its allowance, where
    /// the loops stop, if it needs no more than those. MS stereo is used if it
    /// takes only a few more bits there, and the more the shorter of bits
    /// left/right stereo is: [`LEAST_EXTRA`] at its allowance, and
    /// [`EXTRA_PER_DOUBLING`] more for each doubling of the noise over it, up
    /// to [`MOST_EXTRA`], of left/right stereo's bits, or of one bit a line if
    /// that is less. Where one channel of a granule is silent and the other is
    /// not, MS stereo would put noise in the silent one, and is not used.
    pub fn prefers_middle_side(&self, bits_per_line: Option<f64>) -> bool {
        // Spec reading: this deliberately departs from Annex G.2 a), which
        // switches MS stereo on where the FFT spectra of the channels differ
        // by less than 0.8 of their sum. That holds for channels of which one
        // has up to 9 times the energy of the other, whether or not they have
        // anything in common. MS stereo then gains nothing from their likeness,
        // spreads the louder channel's energy over both, and holds the louder
        // channel's noise to the quieter's allowance.
        //
        // Graded with PEAQ (GstPEAQ 0.6.1, black box) on 51 tracks of nine
        // kinds of music at 44.1 kHz in stereo, against that criterion, the
        // mean grade rose by 0.006 at 96 kbit/s, 0.047 at 128, 0.036 at 192
        // and 0.054 at 320, and by 0.019 at the default variable bitrate, whose
        // streams came out 1.5% smaller. At 96 kbit/s 20 tracks rose, and the
        // worst fell by 0.16.
        //
        // The extra bits pay where frames are short of them: at 96 kbit/s, on
        // 15 of those tracks, at most 0.15 more graded 0.012 lower than 0.2,
        // and 0.25 no higher. Where left/right stereo fits its allowance they
        // only make the frame larger, and allowed 0.1 there two loud tones with
        // nothing in common switched to MS stereo and back from frame to frame.
        // Allowed none, the quieter channel of a panned fade of noise decoded
        // 4 dB too low at 11.025 kHz at level 0.
        //
        // Sparse sounds pay for it where bits are few. A band's mean energy
        // overstates the bits of a few partials, so left/right stereo seems
        // short where it is not. Harmonics panned by 10 or 20 dB, or with
        // nothing in common, may be coded in MS stereo, mostly at 32 to 64
        // kbit/s, but up to 128, with up to 20 dB more noise in the quieter
        // channel. At a variable bitrate they take more bits, at 44.1 kHz at
        // levels of about 30 to 55, and at 24 and 32 kHz up to level 80: 12
        // partials beside another 12 that are 20 dB quieter take 125 kbit/s at
        // level 50, against 93 in left/right stereo. So may the first frame of
        // two sounds that start together, with more noise, at any bitrate.
        if self.one_alone {
            return false;
        }
        let lines = self.lines as f64;
        let log2_noise = bits_per_line.map_or(0.0, |bits| noise_at(&self.left_right, bits * lines));
        let left_right = bits_at(&self.left_right, log2_noise).0;
        let share = (LEAST_EXTRA + EXTRA_PER_DOUBLING * log2_noise).min(MOST_EXTRA);
        let extra = share * left_right.min(lines);
        bits_at(&self.middle_side, log2_noise).0 <= left_right + extra
    }
}

/// The bits that `stretches` take with noise `2^log2_noise` times their
/// channels' least allowed distortion, and how many fewer they take for
/// each doubling of the noise.
fn bits_at(stretches: &[Stretch], log2_noise: f64) -> (f64, f64) {
    let scale = (-log2_noise).exp2();
    (stretches.iter()).fold((0.0, 0.0), |(bits, slope), &Stretch { lines, ratio }| {
        let ratio = ratio * scale;
        (
            bits + lines / 2.0 * approximate_log2(1.0 + ratio),
            slope + lines / 2.0 * ratio / (1.0 + ratio),
        )
    })
}

/// The base 2 logarithm of the noise at which `stretches` take `bits`, or 0
/// if they take fewer at their least allowed distortion, where the loops
/// stop.
fn noise_at(stretches: &[Stretch], bits: f64) -> f64 {
    // Newton's method, which closes in from below after its first step, as
    // the bits fall ever more slowly with the noise.
    let mut log2_noise = 0.0;
    for _ in 0..NOISE_STEPS {
        let (taken, slope) = bits_at(stretches, log2_noise);
        if slope == 0.0 {
            break;
        }
        log2_noise = (log2_noise + (taken - bits) / slope).max(0.0);
    }
    log2_noise
}

/// Turns one granule's left and right lines into the middle and side lines
/// of MS stereo, `M_i = (L_i + R_i) / sqrt(2)` and
/// `S_i = (L_i - R_i) / sqrt(2)` (Annex G.2 b)), which the decoder turns back
/// (clause 2.4.3.4.9.2).
pub fn matrix(
    left: &[f64; GRANULE_LINES],
    right: &[f64; GRANULE_LINES],
) -> ([f64; GRANULE_LINES], [f64; GRANULE_LINES]) {
    (
        std::array::from_fn(|i| (left[i] + right[i]) / SQRT_2),
        std::array::from_fn(|i| (left[i] - right[i]) / SQRT_2),
    )
}

/// The limitation of the side channel's bandwidth (Annex G.2 b)): all side
/// lines above the highest scalefactor band of `block_type` are set to zero.
/// The lines are in the order they are sent.
///
/// Spec reading: this deliberately leaves out the sparsing of the side
/// channel that Annex G.2 b) goes on to describe, which zeroes each pair of
/// side lines in a long scalefactor band whose energy is below `s_sb` times
/// that of the pair's left and right lines, with `s_sb` 0.10 from band 5,
/// rising to 0.90 by band 18, and 1.00 and 1.50 in bands 19 and 20. A pair's
/// side energy never exceeds its left and right energy, so bands 19 and 20
/// would always be mono, and from band 11 (about 2 kHz) a channel 6 dB
/// quieter than the other would be decoded, like the other, at their
/// average: level differences between the channels would be lost.
///
/// Settled by decoding with ffmpeg (black box): at 44.1 kHz, tones with the
/// right channel at half the left decode at 13.5 and 7.7 dB SNR with
/// sparsing, at both 64 and 128 kbit/s, and at 35.2 and 29.6 dB (64 kbit/s)
/// and 59.8 and 54.4 dB (128 kbit/s) without it, against 34 dB (64 kbit/s)
/// and 58 dB (128 kbit/s) in left/right stereo. The same tones in both
/// channels gain the same either way. The conformance test
/// `alike_channels_use_ms_stereo` fails with sparsing.
pub fn limit_side(
    side: &mut [f64; GRANULE_LINES],
    block_type: BlockType,
    sampling_frequency: SamplingFrequency,
) {
    let bands = scalefactor_bands::coding_bands(block_type, sampling_frequency);
    let top = bands.iter().map(|band| band.end()).max().expect("bands");
    side[top..].fill(0.0);
}

/// The allowed distortion of the middle and side channels, from that of the
/// left and right channels.
///
/// Spec gap: Annex G does not say how to find it. The decoder's matrix gives
/// the left and right channels each the mean of the middle and side
/// channels' noise energies, if those are uncorrelated, so allowing each of
/// them the smaller of the left and right allowances in every scalefactor
/// band keeps both within theirs. A band with no energy in one channel
/// allows that channel no noise, which middle and side lines that are not
/// zero could never meet; such a band takes the other channel's allowance,
/// as its noise in the silent channel lies under the other's signal.
pub fn distortion(left: &[f64], right: &[f64]) -> Vec<f64> {
    left.iter()
        .zip(right)
        .map(|(&l, &r)| match (l, r) {
            (0.0, other) | (other, 0.0) => other,
            _ => l.min(r),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether a frame of one granule with the lines `left` and `right`
    /// prefers MS stereo, each band allowed noise 10 dB under its energy;
    /// the same for normal and short blocks.
    fn prefers(left: [f64; GRANULE_LINES], right: [f64; GRANULE_LINES], bits: Option<f64>) -> bool {
        let [normal, short] = [BlockType::Normal, BlockType::Short]
            .map(|block_type| prefers_in(block_type, left, right, bits));
        assert_eq!(normal, short, "{bits:?}");
        normal
    }

    fn prefers_in(
        block_type: BlockType,
        left: [f64; GRANULE_LINES],
        right: [f64; GRANULE_LINES],
        bits: Option<f64>,
    ) -> bool {
        let bands = scalefactor_bands::coding_bands(block_type, SamplingFrequency::Hz44100);
        let allowed = |lines: &[f64; GRANULE_LINES]| -> Vec<f64> {
            (bands.iter())
                .map(|band| {
                    let energy: f64 = lines[band.start..band.end()].iter().map(|x| x * x).sum();
                    0.1 * energy / band.width as f64
                })
                .collect()
        };
        let mut estimate = Estimate::default();
        estimate.add_granule(
            [(&left, &allowed(&left)), (&right, &allowed(&right))],
            bands,
        );
        estimate.prefers_middle_side(bits)
    }

    /// Channels alike are coded in MS stereo at any level, and so are the
    /// same lines panned a little; lines in one channel only, and lines that
    /// have nothing in common and differ in level by 9 dB, are not.
    #[test]
    fn ms_is_preferred_where_the_channels_have_lines_in_common() {
        let lines: [f64; GRANULE_LINES] =
            std::array::from_fn(|i| if i / 2 % 2 == 0 { 1.0 } else { -1.0 } / (i + 1) as f64);
        let apart: [f64; GRANULE_LINES] = std::array::from_fn(|i| lines[i ^ 1].abs());
        let scaled = |by: f64| lines.map(|x| x * by);
        for bits in [None, Some(0.5), Some(1.0), Some(2.0), Some(4.0)] {
            for level in [1e-9, 1.0, 1e9] {
                assert!(prefers(scaled(level), scaled(level), bits), "{bits:?}");
            }
            assert!(prefers(lines, scaled(0.8), bits), "{bits:?}");
        }
        // A tone takes few bits either way.
        let mut tone = [0.0; GRANULE_LINES];
        tone[20..23].copy_from_slice(&[0.2, 1.0, -0.4]);
        for bits in [None, Some(0.3), Some(0.5), Some(2.0), Some(4.0)] {
            for alone in [lines, tone, [1.0; GRANULE_LINES]] {
                assert!(!prefers(alone, [0.0; GRANULE_LINES], bits), "{bits:?}");
                assert!(!prefers([0.0; GRANULE_LINES], alone, bits), "{bits:?}");
            }
        }
        for bits in [None, Some(2.0), Some(4.0)] {
            assert!(!prefers(lines, apart.map(|x| 0.35 * x), bits), "{bits:?}");
        }
        assert!(prefers(
            [0.0; GRANULE_LINES],
            [0.0; GRANULE_LINES],
            Some(1.0)
        ));
    }

    /// A tone beside faint noise, or beside another tone, has nothing in
    /// common with it, and takes few of a frame's bits either way.
    #[test]
    fn ms_is_not_preferred_for_a_tone_in_one_channel() {
        let tone = |at: usize| {
            let mut lines = [0.0; GRANULE_LINES];
            lines[at..at + 3].copy_from_slice(&[0.2, 1.0, -0.4]);
            lines
        };
        let dither: [f64; GRANULE_LINES] =
            std::array::from_fn(|i| if i * i % 7 < 3 { 1e-5 } else { -1e-5 });
        for bits in [None, Some(1.0), Some(2.0), Some(4.0)] {
            for other in [dither, tone(40)] {
                assert!(!prefers(tone(20), other, bits), "{bits:?}");
                assert!(!prefers(other, tone(20), bits), "{bits:?}");
            }
        }
    }

    /// Channels with nothing in common and 1 dB apart in level take a few
    /// more bits in MS stereo, which it may where left/right stereo is short
    /// of bits, and not where it has bits to spare or just enough.
    #[test]
    fn ms_may_take_a_few_more_bits_where_they_are_short() {
        let left = [1.0; GRANULE_LINES];
        let right = std::array::from_fn(|i| if i % 2 == 0 { 0.9 } else { -0.9 });
        for bits in [None, Some(4.0), Some(1.7)] {
            assert!(!prefers(left, right, bits), "{bits:?}");
        }
        for bits in [Some(0.5), Some(1.0)] {
            assert!(prefers(left, right, bits), "{bits:?}");
        }
    }

    /// MS stereo sends no side lines above the bands, so a tone there in one
    /// channel would come out in both.
    #[test]
    fn ms_is_not_preferred_for_a_tone_above_the_bands_in_one_channel() {
        let dither = |seed: usize| -> [f64; GRANULE_LINES] {
            std::array::from_fn(|i| {
                if (i * i + seed * i) % 7 < 3 {
                    1e-5
                } else {
                    -1e-5
                }
            })
        };
        let mut tone = dither(1);
        tone[448..451].copy_from_slice(&[0.2, 1.0, -0.4]);
        for bits in [None, Some(1.0), Some(2.0), Some(4.0)] {
            assert!(!prefers(tone, dither(2), bits), "{bits:?}");
            assert!(!prefers(dither(2), tone, bits), "{bits:?}");
        }
    }

    /// The noise found is the one at which the lines take the bits given.
    #[test]
    fn the_noise_is_found_for_the_bits() {
        let stretches: Vec<Stretch> = (0..22)
            .map(|band| Stretch {
                lines: f64::from(4 + band),
                ratio: 1e5 * 10f64.powf(-0.25 * f64::from(band)),
            })
            .collect();
        for bits in [50.0, 200.0, 500.0] {
            let taken = bits_at(&stretches, noise_at(&stretches, bits)).0;
            assert!((taken / bits - 1.0).abs() < 0.02, "{bits}: {taken}");
        }
        assert_eq!(noise_at(&stretches, 1e5), 0.0);
    }

    #[test]
    fn middle_side_inverts_like_the_decoder() {
        let left: [f64; GRANULE_LINES] = std::array::from_fn(|i| (i % 7) as f64 - 3.0);
        let right: [f64; GRANULE_LINES] = std::array::from_fn(|i| (i % 5) as f64 * 0.5);
        let (m, s) = matrix(&left, &right);
        for i in 0..GRANULE_LINES {
            assert!(((m[i] + s[i]) / SQRT_2 - left[i]).abs() < 1e-12);
            assert!(((m[i] - s[i]) / SQRT_2 - right[i]).abs() < 1e-12);
        }
    }

    /// Lines above the highest band are cleared, and only those.
    #[test]
    fn side_is_limited_to_the_scalefactor_bands() {
        let fs = SamplingFrequency::Hz44100;
        let left: [f64; GRANULE_LINES] = std::array::from_fn(|i| 1.0 + (i % 3) as f64);
        let right = [0.5; GRANULE_LINES];
        for (block_type, top) in [
            (
                BlockType::Normal,
                scalefactor_bands::long_bands(fs)[20].end(),
            ),
            (
                BlockType::Short,
                3 * scalefactor_bands::short_bands(fs)[11].end(),
            ),
        ] {
            let (_, mut side) = matrix(&left, &right);
            limit_side(&mut side, block_type, fs);
            assert!(side[top..].iter().all(|&s| s == 0.0), "{block_type:?}");
            assert!(side[..top].iter().all(|&s| s != 0.0), "{block_type:?}");
        }
    }

    #[test]
    fn middle_and_side_get_the_smaller_allowance() {
        assert_eq!(
            distortion(&[1.0, 0.2, 0.0, 0.0], &[0.5, 0.3, 4.0, 0.0]),
            [0.5, 0.2, 4.0, 0.0]
        );
    }
}
