// Copyright (c) 2026 StayBlue
// SPDX-License-Identifier: MIT

//! The setting of each level of the [`quality`] scale, in one channel and
//! in two: a budget in bits per line per channel, and at the sampling
//! frequencies of MPEG-2.5 a noise offset.
//!
//! Spec gap: neither standard has a scale of quality, nor says how many
//! bits a variable bitrate should spend, or how much noise it should allow.
//! The settings are calibrated with PEAQ (GstPEAQ 0.6.1, black box) as
//! [`quality`] defines the scale: those of [`CALIBRATION_LEVELS`] are the
//! settings whose mean grade over its 51 tracks of nine kinds of music
//! meets each level's target, interpolated between the settings swept.

use crate::header::Version;
use chelys_core::__private::calibration::{self, CALIBRATION_LEVELS};

/// Bits per line per channel, for each of [`CALIBRATION_LEVELS`].
type Budgets = [f64; CALIBRATION_LEVELS.len()];

/// Two channels, calibrated at 44.1 kHz in joint stereo: from 79 kbit/s
/// on average at level 0 to 125 at 50, 182 at 80, 200 at 90 and 263 at 100.
///
/// Swept, each with the typical excess measured at it (see [`Excesses`]),
/// budgets of 76, 84, 92, 100, 110, 120, 132, 146, 160, 172, 184, 196, 208
/// and 220 kbit/s averaged 78, 86, 94, 102, 112, 122, 133, 147, 159, 171,
/// 182, 193, 204 and 213 kbit/s, and mean grades of -3.059, -2.617, -2.084,
/// -1.599, -1.134, -0.829, -0.591, -0.405, -0.283, -0.196, -0.120, -0.055,
/// -0.014 and 0.008. The levels below 100 graded within 0.02 of their
/// targets.
///
/// Level 100 is not at its grade of 0, which 2.445 bits per line, about
/// 210 kbit/s, would meet: it is the highest bitrate, whose mean grade is
/// 0.058, so that the scale ends at the best the encoder gives.
///
/// The variable bitrate by the noise ([`VariableTarget::Noise`]) that the
/// levels were first calibrated on spent more bits on most levels, its
/// noise held at the model's allowance in each frame: 143 kbit/s at level
/// 50, 211 at 80 and 260 at 100; but fewer at the lowest, 72 kbit/s at
/// level 0. At its 215 kbit/s at level 80, a budget of the same total
/// size graded 0.072 higher (48 of 51 tracks higher), PEAQ's measure of
/// level difference (ADBB) falling from 0.30 to -0.06.
///
/// [`VariableTarget::Noise`]: crate::rate::VariableTarget::Noise
const STEREO: Budgets = [
    0.874, 0.984, 1.074, 1.165, 1.267, 1.406, 1.591, 1.834, 2.086, 2.305, 3.621,
];

/// One channel, calibrated at 44.1 kHz on the tracks mixed down to the
/// mean of their channels: from 45 kbit/s on average at level 0 to 70 at
/// 50, 95 at 80 and 109 at 100.
///
/// Swept, budgets of 32, 40, 48, 56, 64, 72, 80, 96, 112, 128 and 144
/// kbit/s averaged 32, 40, 48, 56, 64, 72, 80, 96, 111, 126 and 139 kbit/s,
/// and mean grades of -3.566, -3.403, -2.776, -1.774, -1.072, -0.661,
/// -0.418, -0.115, 0.020, 0.086 and 0.114. The variable bitrate by the
/// noise spent 42 kbit/s at level 0, 85 at 50, 112 at 80 and 128 at 100;
/// at its 114 kbit/s at level 80, a budget of 115 kbit/s, of the same
/// total size, graded 0.132 higher, every track higher. The budgets the
/// sweep gave each level are scaled, by 0.983 at level 0 to 0.992 at 100,
/// so that each level keeps the mean size it had once the budget grows for
/// the tracks whose frames need more bits (see `Demand` in
/// `stream::frame_encoder`).
const MONO: Budgets = [
    1.003, 1.140, 1.228, 1.338, 1.433, 1.575, 1.753, 1.973, 2.149, 2.386, 2.469,
];

/// The budget, in bits per line per channel, of `level` (see
/// [`VariableTarget::Budget`](crate::rate::VariableTarget::Budget)) in
/// `channels` channels at the sampling frequencies of `version`.
///
/// Spec gap: the other sampling frequencies of ISO/IEC 11172-3 and the
/// lower ones of ISO/IEC 13818-3 take the budgets calibrated at 44.1 kHz,
/// in bits per line, as PEAQ grades every stream at 22.05 kHz far below the
/// same stream's grade at 44.1 kHz would be (see [`noise_offset_db`]); the
/// lower ones [`lower_budget_scale`] times them.
///
/// # Panics
///
/// If `level` is above [`MAX_LEVEL`](chelys_core::quality::MAX_LEVEL).
pub(crate) fn bits_per_line(level: u8, channels: usize, version: Version) -> f64 {
    let budgets = match channels {
        1 => &MONO,
        _ => &STEREO,
    };
    let scale = match version {
        Version::Mpeg1 => 1.0,
        Version::Mpeg2 => lower_budget_scale(channels),
    };
    scale * calibration::interpolate(level, budgets)
}

/// What the budgets of the lower sampling frequencies of ISO/IEC 13818-3
/// are multiplied by, chosen so that level 80, at the budget it had then,
/// spent at 22.05 kHz in two channels what the variable bitrate by the
/// noise did at its level 80, about 104 kbit/s on average over 51 tracks of
/// nine kinds of music, rather than 99.
///
/// Spec gap: at 104 kbit/s, level 83 without this, of the same total size
/// as the variable bitrate by the noise at level 80, graded 0.144 higher
/// (38 of 51 tracks higher; PEAQ, GstPEAQ 0.6.1, black box); but the
/// tracks it had given the most bits fell furthest, by up to 0.68, as a
/// budget gives every track alike, and by up to 0.23 once the budget grew
/// for them (see `Demand` in `stream::frame_encoder`), with the mean 0.184
/// higher. At 99 kbit/s, with every level spending what it does at
/// 44.1 kHz, tracks fell by up to 0.40 against level 80 by the noise. With
/// this, level 80 averaged 103.8 kbit/s against its 104.0 and graded 0.111
/// higher, no track lower by more than 0.27; on 25 other tracks, 102.5
/// kbit/s against 101.4 graded 0.170 higher, none lower by more than 0.20.
///
/// It was 1.05 in two channels too until their budgets were calibrated again
/// at 44.1 kHz, which left level 80 at 96.5 kbit/s at 22.05 kHz, graded
/// 0.22 lower there, though far below its target already. At 1.11 it
/// averages 101.8 kbit/s and grades as before.
const fn lower_budget_scale(channels: usize) -> f64 {
    match channels {
        1 => 1.05,
        _ => 1.11,
    }
}

/// The typical mean excess of a stream's frames, in dB, for each of
/// [`CALIBRATION_LEVELS`] (see
/// [`VariableTarget::Budget`](crate::rate::VariableTarget::Budget)): over
/// the 51 tracks the budgets were calibrated on, the median of each
/// track's mean, over its frames, of how far the noise of its noisiest
/// band ran above its allowance, coded from the level's budget without the
/// demand, and 0.25 dB above it, rounded to 0.1 dB.
/// 0.25 dB above the median is where the tracks that need the most bits
/// gained most for the least loss elsewhere, at 22.05 kHz at level 83. In
/// one channel the budget is the one the sweep gave, before it was scaled
/// (see [`MONO`]). In two channels level 100, whose budget was not
/// calibrated again, keeps its first measurement; at 44.1 kHz it would now
/// be 2.6 dB.
type Excesses = [f64; CALIBRATION_LEVELS.len()];

/// Two channels at the sampling frequencies of ISO/IEC 11172-3, measured
/// at 44.1 kHz.
const STEREO_EXCESS: Excesses = [12.6, 11.7, 10.8, 9.8, 8.5, 7.1, 5.7, 4.9, 4.5, 4.3, 3.8];

/// One channel at the sampling frequencies of ISO/IEC 11172-3, measured at
/// 44.1 kHz.
const MONO_EXCESS: Excesses = [8.7, 7.5, 6.5, 5.7, 5.1, 4.6, 4.1, 4.0, 3.8, 3.4, 3.2];

/// Two channels at the lower sampling frequencies of ISO/IEC 13818-3,
/// measured at 22.05 kHz, at the budgets of 44.1 kHz (without
/// [`lower_budget_scale`]). MPEG-2.5 codes by the noise (see
/// [`noise_offset_db`]).
const LOWER_STEREO_EXCESS: Excesses =
    [14.4, 13.9, 13.6, 13.2, 12.6, 11.8, 10.3, 7.8, 5.8, 4.9, 3.5];

/// One channel at the lower sampling frequencies of ISO/IEC 13818-3,
/// measured at 22.05 kHz, as in two channels.
const LOWER_MONO_EXCESS: Excesses = [11.2, 10.8, 10.4, 9.9, 9.4, 7.8, 5.5, 4.5, 4.1, 3.8, 3.7];

/// The typical mean excess, in dB, of `level` in `channels` channels at
/// the sampling frequencies of `version` (see [`Excesses`]).
///
/// Spec gap: the medians differ by sampling frequency as the budgets, in
/// bits per line, do not: at level 40 in two channels, 12.4 dB at
/// 22.05 kHz against 8.3 at 44.1. They were measured at 44.1 and
/// 22.05 kHz, and are taken for the other sampling frequencies of each
/// standard.
///
/// # Panics
///
/// If `level` is above [`MAX_LEVEL`](chelys_core::quality::MAX_LEVEL).
pub(crate) fn typical_excess_db(level: u8, channels: usize, version: Version) -> f64 {
    let excesses = match (version, channels) {
        (Version::Mpeg1, 1) => &MONO_EXCESS,
        (Version::Mpeg1, _) => &STEREO_EXCESS,
        (Version::Mpeg2, 1) => &LOWER_MONO_EXCESS,
        (Version::Mpeg2, _) => &LOWER_STEREO_EXCESS,
    };
    calibration::interpolate(level, excesses)
}

/// Noise offsets in dB, for each of [`CALIBRATION_LEVELS`].
type Offsets = [f64; CALIBRATION_LEVELS.len()];

/// Two channels, calibrated at 44.1 kHz in joint stereo, as the scale's
/// variable bitrate was before its budgets: from 72 kbit/s on average at
/// level 0 to 143 at 50, 211 at 80 and 260 at 100. The offsets were swept
/// from -6 to 12 dB in steps of 1.5 to 3 dB, and rounded to 0.1 dB.
///
/// No offset reaches level 0's grade of -3: the mean grade falls to -2.98
/// at 12 dB, and below that PEAQ stops judging (see [`quality`]), so level
/// 0 is 12 dB. Swept, the mean grade was 0.041 at -6 dB, 0.026 at -3,
/// -0.024 at 0, -0.081 at 1.5, -0.160 at 3, -0.286 at 4.5, -0.467 at 6,
/// -0.894 at 7.5, -1.678 at 9, -2.752 at 10.5 and -2.978 at 12.
const STEREO_OFFSETS: Offsets = [12.0, 10.0, 9.3, 8.6, 7.8, 7.0, 6.0, 4.3, 2.2, 0.1, -1.5];

/// One channel, calibrated as [`STEREO_OFFSETS`] on the tracks mixed down
/// to the mean of their channels: from 42 kbit/s on average at level 0 to
/// 85 at 50, 112 at 80 and 128 at 100.
///
/// As in two channels, no offset reaches -3; the mean grade falls to
/// -2.91 at 9 dB, which is level 0. Swept, the mean grade was 0.089 at
/// -3 dB, -0.016 at 0, -0.113 at 1.5, -0.260 at 3, -0.524 at 4.5, -1.291
/// at 6, -2.793 at 7.5, -2.912 at 9 and -2.384 at 12.
const MONO_OFFSETS: Offsets = [9.0, 7.1, 6.6, 6.2, 5.6, 4.9, 4.3, 3.1, 1.6, 0.2, -0.5];

/// The noise offset, in dB, of `level` (see
/// [`VariableTarget::Noise`](crate::rate::VariableTarget::Noise)) in
/// `channels` channels, at the sampling frequencies of MPEG-2.5.
///
/// Spec gap: MPEG-2.5 takes the offsets calibrated at 44.1 kHz, as PEAQ
/// cannot grade it at all. It keeps the variable bitrate by the noise,
/// rather than a budget: at 8 kHz, at the budgets of levels 0 and 30, a
/// panned fade of noise decoded, in its windows near -63 dB, 1.9 dB too
/// loud in its quieter channel, and quiet bursts of a tone 0.3 dB too
/// quiet, beyond the bounds of the tests
/// `a_panned_fade_keeps_its_image_as_at_the_lower_sampling_frequencies` and
/// `quiet_and_sparse_signals_keep_their_level_as_at_the_lower_sampling_frequencies`,
/// which the offsets meet. An offset is a measure against the
/// psychoacoustic model's allowance, whatever the sampling frequency. At
/// 22.05 kHz, over the tracks converted to it in two channels, the mean
/// grade was -1.031 at -3 dB (142 kbit/s), -1.491 at 0, -2.145 at 3,
/// -2.846 at 6, -3.439 at 9 and -3.770 at 12 (32 kbit/s).
///
/// # Panics
///
/// If `level` is above [`MAX_LEVEL`](chelys_core::quality::MAX_LEVEL).
pub(crate) fn noise_offset_db(level: u8, channels: usize) -> f64 {
    let offsets = match channels {
        1 => &MONO_OFFSETS,
        _ => &STEREO_OFFSETS,
    };
    calibration::interpolate(level, offsets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rate::{StreamRate, VariableTarget};
    use crate::{ChannelMode, Config, Rate};

    /// A higher level never spends fewer bits, nor allows more noise.
    #[test]
    fn the_setting_follows_the_level() {
        let excesses = [
            &STEREO_EXCESS,
            &MONO_EXCESS,
            &LOWER_STEREO_EXCESS,
            &LOWER_MONO_EXCESS,
        ];
        for (table, excesses) in excesses.iter().enumerate() {
            for pair in excesses.windows(2) {
                assert!(pair[1] < pair[0], "excesses {table}: {excesses:?}");
            }
        }
        for (table, budgets) in [&STEREO, &MONO].iter().enumerate() {
            for pair in budgets.windows(2) {
                assert!(pair[1] > pair[0], "budgets {table}: {budgets:?}");
            }
        }
        for (table, offsets) in [&STEREO_OFFSETS, &MONO_OFFSETS].iter().enumerate() {
            for pair in offsets.windows(2) {
                assert!(pair[1] < pair[0], "offsets {table}: {offsets:?}");
            }
        }
    }

    /// A level is a budget of its bits per line in the configuration's own
    /// table, times the lines of every channel, within the bounds, with the
    /// typical excess of its standard and channels; at the sampling
    /// frequencies of MPEG-2.5, the variable rate of its offset.
    #[test]
    fn a_level_lowers_to_its_budget_or_offset() {
        let (stereo, mono) = ((&STEREO, &STEREO_OFFSETS), (&MONO, &MONO_OFFSETS));
        let cases = [
            (44_100, ChannelMode::Stereo, stereo, &STEREO_EXCESS, 2),
            (32_000, ChannelMode::DualChannel, stereo, &STEREO_EXCESS, 2),
            (48_000, ChannelMode::Mono, mono, &MONO_EXCESS, 1),
            (22_050, ChannelMode::Stereo, stereo, &LOWER_STEREO_EXCESS, 2),
            (16_000, ChannelMode::Mono, mono, &LOWER_MONO_EXCESS, 1),
            (11_025, ChannelMode::Stereo, stereo, &LOWER_STEREO_EXCESS, 2),
            (8_000, ChannelMode::Mono, mono, &LOWER_MONO_EXCESS, 1),
        ];
        for (sample_rate, mode, (budgets, offsets), excesses, channels) in cases {
            for (index, level) in CALIBRATION_LEVELS.into_iter().chain([55]).enumerate() {
                let quality = Rate::Quality {
                    level,
                    min_kbps: Some(32),
                    max_kbps: Some(64),
                };
                let setting = |table: &[f64; 11]| {
                    (table.get(index).copied()).unwrap_or_else(|| (table[5] + table[6]) / 2.0)
                };
                let expected = match sample_rate {
                    8_000 | 11_025 | 12_000 => VariableTarget::Noise {
                        noise_offset_db: setting(offsets),
                    },
                    _ => VariableTarget::Budget {
                        bits_per_second: (setting(budgets)
                            * if sample_rate < 32_000 {
                                lower_budget_scale(channels)
                            } else {
                                1.0
                            }
                            * f64::from(sample_rate)
                            * channels as f64)
                            .round()
                            .clamp(32_000.0, 64_000.0)
                            as u32,
                        typical_excess_db: setting(excesses),
                    },
                };
                let config = Config::new(sample_rate, mode, quality).lower().unwrap();
                let StreamRate::Variable(rate) = config.rate else {
                    panic!("{config:?}");
                };
                let context = format!("{sample_rate} Hz {mode:?}, level {level}");
                match (rate.target, expected) {
                    (
                        VariableTarget::Noise { noise_offset_db },
                        VariableTarget::Noise {
                            noise_offset_db: expected,
                        },
                    ) => assert!((noise_offset_db - expected).abs() < 1e-12, "{context}"),
                    (
                        VariableTarget::Budget {
                            bits_per_second,
                            typical_excess_db,
                        },
                        VariableTarget::Budget {
                            bits_per_second: expected_bits,
                            typical_excess_db: expected_db,
                        },
                    ) => {
                        assert_eq!(bits_per_second, expected_bits, "{context}");
                        assert!((typical_excess_db - expected_db).abs() < 1e-12, "{context}");
                    }
                    (target, expected) => assert_eq!(target, expected, "{context}"),
                }
                assert_eq!(
                    (
                        rate.lowest.bits_per_second(),
                        rate.highest.bits_per_second()
                    ),
                    (32_000, 64_000),
                    "{context}"
                );
            }
        }
    }
}
