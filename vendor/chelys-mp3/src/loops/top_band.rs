// Copyright (c) 2026 StayBlue
// SPDX-License-Identifier: MIT

//! The level of the lines above a granule's highest scalefactor band.

use super::inner::step_size;
use crate::granule::{GRANULE_LINES, QuantizedGranule};
use crate::header::SamplingFrequency;
use crate::scalefactor_bands;

/// `granule`, quantised from the lines `xr`, with the lines above its
/// highest scalefactor band (see
/// [`lines_above_bands`](scalefactor_bands::lines_above_bands)) given back
/// their level: in each window, the lines quantised to zero are raised to
/// ±1, the largest first, while each brings the energy the decoder
/// requantises closer to the energy of the window's lines in `xr`. `None`
/// if no line is raised, or if the granule would then take more than
/// `available_bits`.
///
/// Spec reading: this deliberately departs from clause C.1.5.4.4.1, which
/// quantises every line with `nint(x^0.75 - 0.0946)`. Those lines have no
/// scalefactor and no allowed distortion: their noise follows the global
/// step (clause C.1.5.4.3). At the steps of the higher bitrates, most of
/// them lie under half a step and quantise to zero, and the rest to ±1, so
/// the band decodes several dB under its level. PEAQ's measures of level
/// difference (ADBB, from the detection probability of ITU-R BS.1387-2,
/// clause 4.7) count that loss: in its bands from 16 to 18 kHz, 23% of the
/// frames of 51 tracks of nine kinds of music at 192 kbit/s in stereo at
/// 44.1 kHz decoded at least 1 dB under the input (measured on chelys's
/// output with the FFT ear model of that clause; it reproduced GstPEAQ's
/// ADBB to 0.03 on average).
///
/// Graded with PEAQ (GstPEAQ 0.6.1, black box) on those tracks, with the
/// level kept only above the highest band, the mean grade rose by 0.071 at
/// 96 kbit/s, 0.044 at 128 and 0.005 at 192, mostly through PEAQ's test
/// bandwidth (BandwidthTestB), which rose from 674 to 689 FFT lines at
/// 96 kbit/s and from 729 to 746 at 128. Kept in every band, the level cost
/// the other bands the bits they needed for their noise: at 192 kbit/s
/// the grade fell by 0.038, the total noise to mask ratio (Total NMRB) rose
/// from -15.0 to -14.4 dB, and only 5 of the 51 tracks rose. At 22.05 kHz,
/// where the lines above the highest band lie from 10 kHz up, it fell by
/// 0.008 at 64 kbit/s in stereo, and so it is used only where they lie
/// from 15 kHz up (see [`keeps_level_above_bands`]).
pub fn level_above_bands(
    granule: &QuantizedGranule,
    xr: &[f64; GRANULE_LINES],
    sampling_frequency: SamplingFrequency,
    available_bits: usize,
) -> Option<QuantizedGranule> {
    let block_type = granule.block_type;
    // No scalefactor amplifies these lines: they requantise to their value
    // times the global step.
    let unit = step_size(granule.global_gain).powi(2);
    let mut values = granule.values;
    let mut raised = false;
    for window in 0..scalefactor_bands::windows(block_type) {
        let lines = scalefactor_bands::lines_above_bands(block_type, sampling_frequency, window);
        let energy: f64 = xr[lines.clone()].iter().map(|x| x * x).sum();
        let requantised: f64 = (values[lines.clone()].iter())
            .map(|v| f64::from(v.unsigned_abs()).powf(4.0 / 3.0).powi(2) * unit)
            .sum();
        // Each line raised adds `unit` to the energy, which brings it closer
        // while it falls short by more than half of that.
        let mut short_by = energy - requantised;
        if short_by <= unit / 2.0 {
            continue;
        }
        let mut zeros: Vec<usize> = lines.filter(|&i| values[i] == 0 && xr[i] != 0.0).collect();
        zeros.sort_unstable_by(|&a, &b| xr[b].abs().total_cmp(&xr[a].abs()));
        for line in zeros {
            if short_by <= unit / 2.0 {
                break;
            }
            values[line] = if xr[line].is_sign_negative() { -1 } else { 1 };
            short_by -= unit;
            raised = true;
        }
    }
    if !raised {
        return None;
    }
    let mut kept =
        QuantizedGranule::new(granule.global_gain, values, block_type, sampling_frequency);
    kept.scalefactors = granule.scalefactors.clone();
    (kept.bit_len() <= available_bits).then_some(kept)
}

/// Whether the lines above the highest scalefactor band of a long block at
/// `sampling_frequency` lie from 15 kHz up, where [`level_above_bands`] is
/// used: at 44.1 and 48 kHz, where they start at 16 kHz, and at 32 kHz,
/// where they start at 15.3 kHz (not graded).
pub fn keeps_level_above_bands(sampling_frequency: SamplingFrequency) -> bool {
    let start = scalefactor_bands::lines_above_bands(
        crate::granule::BlockType::Normal,
        sampling_frequency,
        0,
    )
    .start;
    let line_hz = f64::from(sampling_frequency.hz()) / 2.0 / GRANULE_LINES as f64;
    start as f64 * line_hz >= 15_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::granule::BlockType;

    const FS: SamplingFrequency = SamplingFrequency::Hz44100;

    /// Lines under half a step quantise to zero; raised to ±1, the largest
    /// first and with their signs, until the band's energy is within half
    /// a line's of the input's, they give it back its level, and nothing
    /// below the band changes.
    #[test]
    fn the_lines_above_the_bands_get_back_their_energy() {
        let global_gain = 210; // a step of 1
        let lines = scalefactor_bands::lines_above_bands(BlockType::Normal, FS, 0);
        let mut xr = [0.0; GRANULE_LINES];
        xr[10] = 7.0;
        for (n, line) in lines.clone().enumerate() {
            let magnitude = 0.45 * (1.0 - 1e-4 * n as f64);
            xr[line] = if n % 2 == 0 { magnitude } else { -magnitude };
        }
        let values = crate::loops::quantize(&xr, global_gain).unwrap();
        assert!(values[lines.clone()].iter().all(|&v| v == 0));
        let granule = QuantizedGranule::new(global_gain, values, BlockType::Normal, FS);
        let kept = level_above_bands(&granule, &xr, FS, usize::MAX).expect("raised");
        assert_eq!(kept.values[..lines.start], granule.values[..lines.start]);
        let raised = lines.clone().filter(|&i| kept.values[i] != 0).count();
        assert!(
            kept.values[lines.start..lines.start + raised]
                .iter()
                .all(|&v| v != 0)
        );
        for line in lines.clone() {
            assert!(
                kept.values[line] == 0
                    || f64::from(kept.values[line]).signum() == xr[line].signum()
            );
        }
        let energy: f64 = xr[lines].iter().map(|x| x * x).sum();
        assert!(
            (energy - raised as f64).abs() <= 0.5,
            "{energy} against {raised}"
        );
    }

    /// The granule is kept as it was if raising the lines takes more bits
    /// than it has.
    #[test]
    fn nothing_is_raised_beyond_the_available_bits() {
        let lines = scalefactor_bands::lines_above_bands(BlockType::Normal, FS, 0);
        let mut xr = [0.0; GRANULE_LINES];
        xr[lines.clone()].fill(0.7);
        let granule = QuantizedGranule::new(210, [0; GRANULE_LINES], BlockType::Normal, FS);
        let bits = granule.bit_len();
        assert!(level_above_bands(&granule, &xr, FS, bits).is_none());
        assert!(level_above_bands(&granule, &xr, FS, usize::MAX).is_some());
    }

    #[test]
    fn the_level_is_kept_at_the_sampling_frequencies_of_iso_11172_3_only() {
        let kept: Vec<_> = (SamplingFrequency::ALL.into_iter())
            .filter(|&fs| keeps_level_above_bands(fs))
            .collect();
        assert_eq!(
            kept,
            [
                SamplingFrequency::Hz44100,
                SamplingFrequency::Hz48000,
                SamplingFrequency::Hz32000,
            ]
        );
    }
}
