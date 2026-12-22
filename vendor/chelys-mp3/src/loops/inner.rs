// Copyright (c) 2026 StayBlue
// SPDX-License-Identifier: MIT

//! Quantisation of frequency lines (clause C.1.5.4.4.1) and the inner
//! iteration loop that sets the step size (clause C.1.5.4.4, figure C.9.c).

use crate::granule::{BlockType, GRANULE_LINES, QuantizedGranule};
use crate::header::SamplingFrequency;
use crate::huffman::MAX_MAGNITUDE;
use crate::huffman::{Counted, SpectrumCoding};
use crate::scalefactor_bands;
use crate::scalefactor_bands::Band;

/// Spec gap: clause C.1.5.4.1 sets `global_gain = qquant + system_constant`
/// and leaves the constant to the implementation. The decoder requantises with
/// `2^((global_gain - 210) / 4)` (clause 2.4.3.4.7.1), so with `xr` on the
/// decoder's scale, taking `qquant + quantanf = global_gain - 210` in the
/// quantizer of clause C.1.5.4.4.1 makes it the inverse of the decoder's
/// requantizer.
const GLOBAL_GAIN_OFFSET: i32 = 210;

/// The quantizer step size of `global_gain`, `2^((global_gain - 210) / 4)`.
pub fn step_size(global_gain: u8) -> f64 {
    (f64::from(i32::from(global_gain) - GLOBAL_GAIN_OFFSET) / 4.0).exp2()
}

/// `step_size(global_gain)^-0.75`, by which [`Lines::quantize`] multiplies
/// the lines' powers, from a table of every `global_gain`.
fn scale(global_gain: u8) -> f64 {
    static TABLE: std::sync::OnceLock<[f64; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        std::array::from_fn(|global_gain| step_size(global_gain as u8).powf(-0.75))
    });
    table[usize::from(global_gain)]
}

/// Quantises `xr` with step size `global_gain`:
/// `ix(i) = nint((|xr(i)| / 2^((global_gain - 210) / 4))^0.75 - 0.0946)`,
/// carrying the sign of `xr(i)`. Returns `None` if a magnitude would exceed
/// the largest the Huffman tables can code (clause C.1.5.4.4.2).
#[cfg(any(test, feature = "unstable"))]
pub fn quantize(xr: &[f64; GRANULE_LINES], global_gain: u8) -> Option<[i32; GRANULE_LINES]> {
    (Lines::new(xr).quantize(global_gain)).map(|magnitudes| with_signs(&magnitudes, xr))
}

/// The quantised values of the lines `xr`, given their magnitudes. A line of
/// -0.0 counts as positive, as where a band of intensity stereo is filled.
pub fn with_signs(
    magnitudes: &[i16; GRANULE_LINES],
    xr: &[f64; GRANULE_LINES],
) -> [i32; GRANULE_LINES] {
    let mut values = [0; GRANULE_LINES];
    for ((value, &magnitude), xr) in values.iter_mut().zip(magnitudes).zip(xr) {
        let magnitude = i32::from(magnitude);
        *value = if *xr < 0.0 { -magnitude } else { magnitude };
    }
    values
}

/// A granule's lines with their magnitudes raised to the power 0.75 once, so
/// that each step size tried costs one multiplication per line:
/// `(|xr| / step)^0.75 = |xr|^0.75 * step^-0.75`.
#[derive(Clone)]
pub struct Lines {
    xr: [f64; GRANULE_LINES],
    powered: [f64; GRANULE_LINES],
    /// One past the last line that is not zero: those above quantise to
    /// zero at every step.
    end: usize,
}

impl Lines {
    pub fn new(xr: &[f64; GRANULE_LINES]) -> Self {
        Self::with_powers(xr, xr.map(power_three_quarters))
    }

    fn with_powers(xr: &[f64; GRANULE_LINES], powered: [f64; GRANULE_LINES]) -> Self {
        Self {
            xr: *xr,
            powered,
            end: end(xr),
        }
    }

    /// Makes these lines `xr` with each of the `bands` multiplied by its
    /// factor in `factors`, given that those of `applied` were last, and
    /// sets `applied` to them: only the bands whose factor changes are
    /// multiplied again and take their powers again. Lines above the last
    /// band stay as `xr` has them.
    pub fn amplify(
        &mut self,
        xr: &[f64; GRANULE_LINES],
        bands: &[Band],
        factors: &[f64],
        applied: &mut [f64],
    ) {
        for ((band, &factor), applied) in bands.iter().zip(factors).zip(applied) {
            if factor == *applied {
                continue;
            }
            *applied = factor;
            let lines = band.start..band.end();
            let lines = (self.xr[lines.clone()].iter_mut())
                .zip(&mut self.powered[lines.clone()])
                .zip(&xr[lines]);
            for ((line, powered), &x) in lines {
                *line = x * factor;
                *powered = power_three_quarters(*line);
            }
        }
        self.end = end(&self.xr);
    }

    pub fn xr(&self) -> &[f64; GRANULE_LINES] {
        &self.xr
    }

    /// The magnitudes that [`quantize`] gives these lines.
    pub fn quantize(&self, global_gain: u8) -> Option<[i16; GRANULE_LINES]> {
        let magnitudes = self.magnitudes(global_gain);
        codable(&magnitudes).then_some(magnitudes)
    }

    /// The magnitudes of these lines, each at most [`BEYOND_MAGNITUDE`].
    fn magnitudes(&self, global_gain: u8) -> [i16; GRANULE_LINES] {
        let scale = scale(global_gain);
        // From the last line up whose power reaches this, every magnitude
        // is zero: it lies under the power that rounds to 1 by far more
        // than the rounding of either side.
        let least = (0.5 + 0.0946) * (1.0 - 1e-9) / scale;
        let end = (self.powered[..self.end]
            .iter()
            .rposition(|&powered| powered >= least))
        .map_or(0, |last| last + 1);
        let mut magnitudes = [0; GRANULE_LINES];
        for (magnitude, &powered) in magnitudes[..end].iter_mut().zip(&self.powered) {
            *magnitude = round_to_magnitude(powered * scale - 0.0946);
        }
        magnitudes
    }
}

/// Whether the Huffman tables can code all `magnitudes` (clause
/// C.1.5.4.4.2).
fn codable(magnitudes: &[i16]) -> bool {
    magnitudes.iter().copied().fold(0, i16::max) <= MAX_MAGNITUDE as i16
}

/// One past the last of the lines `xr` that is not zero.
fn end(xr: &[f64; GRANULE_LINES]) -> usize {
    xr.iter()
        .rposition(|&x| x != 0.0)
        .map_or(0, |last| last + 1)
}

/// `|x|^0.75`, as `(|x| * |x|^0.5)^0.5`: two square roots, which the
/// processor computes, rather than a call to the C library's `pow`. It
/// differs from `pow` by about the last bit.
fn power_three_quarters(x: f64) -> f64 {
    let x = x.abs();
    (x * x.sqrt()).sqrt()
}

/// `nint(x)`, rounding halves away from zero as [`f64::round`] does, for
/// `x` from -0.25 up, and at most [`BEYOND_MAGNITUDE`], beyond
/// [`MAX_MAGNITUDE`]. Without SSE4.1, `f64::round` is a call to the C
/// library, and a conversion to an integer is taken one line at a time;
/// this takes only additions and comparisons, which the compiler can
/// vectorise, and gives the same values.
fn round_to_magnitude(x: f64) -> i16 {
    let most = f64::from(BEYOND_MAGNITUDE);
    let x = if x > most { most } else { x };
    // Exact: from 2^52 on, the integers are the doubles, so adding it
    // rounds `x` to the nearest one, halves to the even one, and
    // subtracting it again gives that. Just below 2^52 the doubles are
    // 1/2 apart, so that a negative `x` from -0.25 up gives 0.
    let shifted = x + TWO_POW_52;
    let nearest = shifted - TWO_POW_52;
    // Exact, as `x` and the nearest integer lie within 1/2 of each other: a
    // half rounded down to the even integer is rounded up instead.
    let half_down = i16::from(x - nearest == 0.5);
    // 2^52 plus an integer holds it in the low bits of its mantissa.
    shifted.to_bits() as i16 + half_down
}

/// `2^52`, from which on the doubles are spaced 1 apart.
const TWO_POW_52: f64 = 4_503_599_627_370_496.0;

/// A magnitude that the Huffman tables cannot code.
const BEYOND_MAGNITUDE: i16 = 2 * MAX_MAGNITUDE as i16;

/// The inner iteration loop (clause C.1.5.4.4, figure C.9.c): quantises
/// `xr`, the lines of a granule of `block_type` in the order they are sent,
/// with the smallest step size whose Huffman coding fits in
/// `available_bits`, or returns `None` if not even the largest step does.
///
/// The loop raises the step size one `global_gain` at a time until the
/// quantised values are within the range of the tables (clause C.1.5.4.4.2)
/// and their bits fit. Spec reading: the decision in figure C.9.c has its "y"
/// and "n" swapped relative to that text, which is followed.
///
/// Spec reading: figure C.9.c counts the bits of every step it tries. Here,
/// whether they fit is often settled by bounds on them instead (see
/// [`Counted::bits_between`]), without searching every split of the
/// `big_values` regions, for speed. The answer is always the one the count
/// gives, so the loop tries the same steps and keeps the same one.
///
/// Spec gap: clause C.1.5.4.2.1 leaves the starting step, `quantanf`, to the
/// implementation, asking that the first iteration need more bits than are
/// available and suggesting it be adapted to the bitrate and the signal to
/// save iterations. The formula it gives, `system_const * log_c(sfm)`,
/// leaves `system_const` and `c` open, and as the spectral flatness `sfm`
/// does not change with the level of the lines, it cannot give a step that
/// depends on it, as the step that fits does. It is not used: the search
/// starts from `start_gain` if given, as the outer loop does with the step
/// of its last iteration, and otherwise from `estimated_gain`.
/// Spec reading: that step may already fit, and the search then goes to
/// finer steps, which the loop of figure C.9.c never does. Either way it
/// ends on a step that fits with the next finer step not fitting, as that
/// loop would started from that finer step.
///
/// A granule whose lines are all zero skips the loop (figure C.9.a).
#[cfg(any(test, feature = "unstable"))]
pub fn inner_loop(
    xr: &[f64; GRANULE_LINES],
    available_bits: usize,
    block_type: BlockType,
    sampling_frequency: SamplingFrequency,
    start_gain: Option<u8>,
) -> Option<QuantizedGranule> {
    inner_loop_lines(
        &Lines::new(xr),
        available_bits,
        block_type,
        sampling_frequency,
        start_gain,
    )
}

/// [`inner_loop`] for the [`Lines`] `lines`.
#[cfg(any(test, feature = "unstable"))]
pub fn inner_loop_lines(
    lines: &Lines,
    available_bits: usize,
    block_type: BlockType,
    sampling_frequency: SamplingFrequency,
    start_gain: Option<u8>,
) -> Option<QuantizedGranule> {
    inner_loop_step(
        lines,
        available_bits,
        block_type,
        sampling_frequency,
        start_gain,
        None,
    )
    .map(|step| step.granule(lines.xr(), block_type, sampling_frequency))
}

/// [`inner_loop_lines`], giving the step it ends on, whose granule, with
/// its Huffman coding, is made only if it is kept. Without `start_gain`,
/// the search starts from the step `estimate` gives, if it is that of
/// `lines`, or from that of [`estimated_gain`].
pub fn inner_loop_step(
    lines: &Lines,
    available_bits: usize,
    block_type: BlockType,
    sampling_frequency: SamplingFrequency,
    start_gain: Option<u8>,
    estimate: Option<&StepEstimate>,
) -> Option<Box<Step>> {
    let bands = scalefactor_bands::coding_bands(block_type, sampling_frequency);
    if lines.xr.iter().all(|&x| x == 0.0) {
        let magnitudes = [0; GRANULE_LINES];
        return Some(Box::new(Step {
            global_gain: 0,
            magnitudes,
            counted: SpectrumCoding::count(&magnitudes, block_type, bands, sampling_frequency),
        }));
    }
    // A step that fits, with its magnitudes; the granule is made only for the
    // step the search ends on.
    let attempt = |global_gain: u8| {
        let magnitudes = lines.quantize(global_gain)?;
        let counted = SpectrumCoding::count(&magnitudes, block_type, bands, sampling_frequency);
        counted.bits_between(0, available_bits).then(|| {
            Box::new(Step {
                global_gain,
                magnitudes,
                counted,
            })
        })
    };
    // Each search keeps the step it ends on, so that no step is quantised
    // twice.
    let start = start_gain.unwrap_or_else(|| match estimate {
        Some(estimate) => estimate.gain(available_bits),
        None => estimated_gain(lines, available_bits),
    });
    if let Some(mut step) = attempt(start) {
        // Finer steps while they fit.
        while let Some(finer) = step.global_gain.checked_sub(1).and_then(attempt) {
            step = finer;
        }
        return Some(step);
    }
    // Coarser steps until one fits: doubling the distance, then bisecting.
    let (mut over, mut distance) = (start, 1u8);
    let fits = loop {
        let next = over.saturating_add(distance);
        if let Some(step) = attempt(next) {
            break step;
        }
        if next == u8::MAX {
            return None;
        }
        over = next;
        distance = distance.saturating_mul(2);
    };
    Some(bisect_between(&attempt, over, fits))
}

/// The last resort for `lines` that do not fit in `available_bits` even at
/// the coarsest step, where [`inner_loop_step`] gives `None`: the coarsest
/// step, keeping the values of the most lines from the lowest up whose
/// Huffman coding fits, and zeroing the rest. A granule whose values are
/// all zero takes no bits, so one always fits. The lines are in the order
/// they are sent: the highest bands are zeroed, in short blocks those of
/// every window, though the cut may fall between a band's windows.
///
/// Spec gap: see `outer_loop`, which takes this step where nothing else
/// fits. Fewer lines may take more bits, as values are coded in pairs and
/// quadruples, so every number of lines is tried, from the most down,
/// rather than bisected; this path is taken only for lines far beyond
/// full scale.
pub fn truncated_step(
    lines: &Lines,
    available_bits: usize,
    block_type: BlockType,
    sampling_frequency: SamplingFrequency,
) -> Box<Step> {
    let bands = scalefactor_bands::coding_bands(block_type, sampling_frequency);
    let all = lines.magnitudes(u8::MAX);
    let attempt = |end: usize| {
        let mut magnitudes = [0; GRANULE_LINES];
        magnitudes[..end].copy_from_slice(&all[..end]);
        if !codable(&magnitudes) {
            return None;
        }
        let counted = SpectrumCoding::count(&magnitudes, block_type, bands, sampling_frequency);
        counted.bits_between(0, available_bits).then(|| {
            Box::new(Step {
                global_gain: u8::MAX,
                magnitudes,
                counted,
            })
        })
    };
    (0..=lines.end)
        .rev()
        .find_map(attempt)
        .expect("values that are all zero take no bits")
}

/// A step size, the magnitudes quantised with it, and their counts.
pub struct Step {
    pub global_gain: u8,
    pub magnitudes: [i16; GRANULE_LINES],
    /// The magnitudes counted for their coding, which the step's granule is
    /// made with.
    counted: Counted,
}

impl Step {
    /// The granule of the step, quantised from the lines `xr`, with all
    /// scalefactors zero.
    pub fn granule(
        &self,
        xr: &[f64; GRANULE_LINES],
        block_type: BlockType,
        sampling_frequency: SamplingFrequency,
    ) -> QuantizedGranule {
        QuantizedGranule::with_coding(
            self.global_gain,
            with_signs(&self.magnitudes, xr),
            block_type,
            sampling_frequency,
            self.counted.choose(),
        )
    }
}

/// The bits that the Huffman coding of a granule is estimated to need for
/// each value that is not zero, by [`estimated_gain`]. This and
/// [`ESTIMATED_BITS_PER_MAGNITUDE_BIT`] were fitted by least squares to the
/// bits counted at the steps around those the inner loop ended on, for the
/// granules of a 4.7-minute track of pop music at 128 kbit/s.
const ESTIMATED_BITS_PER_VALUE: f64 = 2.7;
/// The bits that the Huffman coding of a granule is estimated to need for
/// each bit of the magnitude of a value above that of 1, by
/// [`estimated_gain`].
const ESTIMATED_BITS_PER_MAGNITUDE_BIT: f64 = 1.12;

/// The step from which the inner loop searches when it has none from the
/// outer loop: the finest at which the Huffman coding of `lines` is
/// estimated to need at most `available_bits`.
///
/// The bits are estimated from the values quantised at each step, as
/// [`ESTIMATED_BITS_PER_VALUE`] for each value that is not zero and
/// [`ESTIMATED_BITS_PER_MAGNITUDE_BIT`] for each bit of its magnitude.
/// Each line is quantised to zero only from a step on, and each step
/// finer adds 3/16 of a bit to the magnitude of every value that is not.
/// So the estimate takes only the step at which each line's value stops
/// being zero, from the logarithm of its power `|xr|^0.75`.
///
/// On the granules that the constants were fitted to, the estimate is
/// within a step of the step the loop ends on for 95% of them; at other
/// bitrates and sampling frequencies, within two for almost all. The loop
/// then takes two or three steps instead of the ten or so of a bisection
/// of the whole range of `global_gain`.
fn estimated_gain(lines: &Lines, available_bits: usize) -> u8 {
    StepEstimate::new(lines).gain(available_bits)
}

/// A granule's lines as they are, without scalefactors, and the estimate
/// of the inner loop's first step for them, each worked out once for lines
/// that are quantised again with other bits, as at each bitrate a frame is
/// tried at.
pub struct Unscaled {
    pub lines: Lines,
    estimate: std::cell::OnceCell<StepEstimate>,
}

impl Unscaled {
    pub fn new(xr: &[f64; GRANULE_LINES]) -> Self {
        Self {
            lines: Lines::new(xr),
            estimate: std::cell::OnceCell::new(),
        }
    }

    pub fn estimate(&self) -> &StepEstimate {
        self.estimate.get_or_init(|| StepEstimate::new(&self.lines))
    }
}

/// What [`estimated_gain`] takes of a granule's lines.
pub struct StepEstimate {
    /// The lines whose values stop being zero at each step.
    steps: [u16; 257],
}

impl StepEstimate {
    pub fn new(lines: &Lines) -> Self {
        // The values of a line are not zero up to the step `z` where
        // `powered * 2^(-3/16 (z - 210)) - 0.0946 >= 0.5`. Lines that are zero
        // at every step are left out, and those that are zero at none are
        // counted as if they were from the step after the coarsest.
        let mut steps = [0u16; 257];
        let lowest_nonzero = (0.5f64 + 0.0946).log2();
        for &powered in &lines.powered[..lines.end] {
            if powered == 0.0 {
                continue;
            }
            let z = f64::from(GLOBAL_GAIN_OFFSET)
                + (approximate_log2(powered) - lowest_nonzero) * 16.0 / 3.0;
            if z >= 0.0 {
                // Converted as an `i32`, which takes fewer instructions than
                // a `usize`, the same in this range.
                steps[z.min(256.0) as i32 as usize] += 1;
            }
        }
        Self { steps }
    }

    /// [`estimated_gain`] for the lines of this estimate.
    pub fn gain(&self, available_bits: usize) -> u8 {
        let steps = &self.steps;
        // From the coarsest step down: the values not zero, and the bits of
        // their magnitudes in steps of 3/16 of a bit.
        let (mut values, mut magnitude_steps) = (u32::from(steps[256]), 0u32);
        for global_gain in (0..=u8::MAX).rev() {
            magnitude_steps += values;
            values += u32::from(steps[usize::from(global_gain)]);
            let bits = ESTIMATED_BITS_PER_VALUE * f64::from(values)
                + ESTIMATED_BITS_PER_MAGNITUDE_BIT * 3.0 / 16.0 * f64::from(magnitude_steps);
            if bits > available_bits as f64 {
                return global_gain.saturating_add(1);
            }
        }
        0
    }
}

/// `log2(x)` for positive normal `x`, within 0.09: the bits of `x` taken as
/// a fixed-point number, where the exponent gives the integer part and the
/// mantissa `m` the fraction, approximating `log2(1 + m)` with `m`. It
/// takes no call to the C library, and its error is within half of the
/// 3/16 of a bit between steps.
pub fn approximate_log2(x: f64) -> f64 {
    const MANTISSA_BITS: u32 = 52;
    const EXPONENT_BIAS: f64 = 1023.0;
    // The bits of a positive `x` are below 2^63, so they convert as an `i64`
    // to the same value as they would as a `u64`, which takes more
    // instructions.
    (x.to_bits() as i64) as f64 / (1u64 << MANTISSA_BITS) as f64 - EXPONENT_BIAS
}

/// Narrows `over`, which does not fit, and the step of `fits`, which does,
/// to adjacent steps and returns the one that fits. Spec gap: this assumes
/// that larger steps never need more bits, which the Huffman tables do not
/// quite guarantee; the search in [`inner_loop`] then ends on a step whose
/// next finer step does not fit.
fn bisect_between(
    attempt: &impl Fn(u8) -> Option<Box<Step>>,
    mut over: u8,
    mut fits: Box<Step>,
) -> Box<Step> {
    while fits.global_gain - over > 1 {
        let middle = over + (fits.global_gain - over) / 2;
        match attempt(middle) {
            Some(step) => fits = step,
            None => over = middle,
        }
    }
    fits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_of_negative_zero_takes_a_positive_value() {
        let mut xr = [0.0; GRANULE_LINES];
        xr[..3].copy_from_slice(&[-0.0, -1.0, 1.0]);
        let values = with_signs(&[1; GRANULE_LINES], &xr);
        assert_eq!(values[..3], [1, -1, 1]);
    }

    /// The decoder restores `sign(ix) * |ix|^(4/3) * 2^((global_gain - 210) / 4)`
    /// (clause 2.4.3.4.7.1), so values on the quantizer's grid come back
    /// unchanged.
    #[test]
    fn values_on_the_grid_survive_requantisation() {
        let global_gain = 190;
        let step = 2f64.powf((190.0 - 210.0) / 4.0);
        let mut xr = [0.0; GRANULE_LINES];
        for (i, xr) in xr.iter_mut().enumerate().take(20) {
            let ix = i as f64 - 10.0;
            *xr = ix.signum() * ix.abs().powf(4.0 / 3.0) * step;
        }
        let ix = quantize(&xr, global_gain).unwrap();
        assert_eq!(
            &ix[..20],
            &std::array::from_fn::<i32, 20, _>(|i| i as i32 - 10)
        );
    }

    /// The -0.0946 offset rounds magnitudes just over halfway down.
    #[test]
    fn rounds_with_the_offset() {
        let mut xr = [0.0; GRANULE_LINES];
        // 0.55^(4/3) quantises to nint(0.55 - 0.0946) = 0; 0.6^(4/3) to 1.
        xr[0] = 0.55f64.powf(4.0 / 3.0);
        xr[1] = -(0.6f64.powf(4.0 / 3.0));
        let ix = quantize(&xr, 210).unwrap();
        assert_eq!(ix[..2], [0, -1]);
    }

    #[test]
    fn rounds_as_f64_round_does() {
        let mut x = 0.0f64;
        let mut cases = vec![
            -0.25,
            -0.0946,
            -0.0,
            0.0,
            0.5,
            1.5,
            2.5,
            8191.5,
            1e300,
            f64::MAX,
        ];
        for _ in 0..200_000 {
            x = (x * 1.618_033_988_7 + 0.123_456_789) % 9000.0;
            cases.extend([
                x,
                x.floor() + 0.5,
                // The value just below the half.
                f64::from_bits((x.floor() + 0.5).to_bits() - 1),
            ]);
        }
        for x in cases {
            let expected = x.round().min(f64::from(BEYOND_MAGNITUDE)) as i16;
            assert_eq!(round_to_magnitude(x), expected, "{x}");
        }
    }

    #[test]
    fn approximate_log2_is_within_half_a_step() {
        let mut x = f64::MIN_POSITIVE;
        while x < 1e300 {
            let error = (approximate_log2(x) - x.log2()).abs();
            assert!(error <= 0.09, "{x}: {error}");
            x *= 1.0137;
        }
    }

    #[test]
    fn rejects_magnitudes_the_tables_cannot_code() {
        let mut xr = [0.0; GRANULE_LINES];
        xr[0] = 10_000f64.powf(4.0 / 3.0);
        assert!(quantize(&xr, 210).is_none());
        assert!(quantize(&xr, 230).is_some());
    }

    fn tone_granule() -> [f64; GRANULE_LINES] {
        std::array::from_fn(|i| {
            let decay = (-(i as f64) / 60.0).exp();
            0.3 * decay * if i % 3 == 0 { 1.0 } else { -0.6 }
        })
    }

    #[test]
    fn inner_loop_uses_the_finest_step_that_fits() {
        let fs = SamplingFrequency::Hz44100;
        let bands = scalefactor_bands::long_bands(fs);
        let xr = tone_granule();
        for available in [100, 400, 1500, 4000] {
            let granule = inner_loop(&xr, available, BlockType::Normal, fs, None).unwrap();
            let bits = granule.coding.bit_count(&granule.values, bands);
            assert!(bits <= available, "{bits} bits for {available}");
            // One step finer either leaves the tables' range or needs too many bits.
            let finer = quantize(&xr, granule.global_gain - 1).map(|values| {
                let finer =
                    QuantizedGranule::new(granule.global_gain - 1, values, BlockType::Normal, fs);
                finer.coding.bit_count(&finer.values, bands)
            });
            assert!(finer.is_none_or(|bits| bits > available), "{available}");
        }
    }

    /// Wherever the search starts, it ends on the same step.
    #[test]
    fn inner_loop_ends_on_the_same_step_from_any_start() {
        let fs = SamplingFrequency::Hz44100;
        let xr = tone_granule();
        let expected = inner_loop(&xr, 800, BlockType::Normal, fs, None)
            .unwrap()
            .global_gain;
        for start in [0, 100, expected - 1, expected, expected + 1, 200, 255] {
            let granule = inner_loop(&xr, 800, BlockType::Normal, fs, Some(start)).unwrap();
            assert_eq!(granule.global_gain, expected, "from {start}");
        }
    }

    #[test]
    fn inner_loop_gives_up_when_nothing_fits() {
        // Lines so loud that even the largest step leaves 1s in every pair.
        let xr = [1e6; GRANULE_LINES];
        assert!(inner_loop(&xr, 10, BlockType::Normal, SamplingFrequency::Hz44100, None).is_none());
    }

    #[test]
    fn inner_loop_skips_silence() {
        let granule = inner_loop(
            &[0.0; GRANULE_LINES],
            0,
            BlockType::Short,
            SamplingFrequency::Hz32000,
            None,
        )
        .unwrap();
        assert!(granule.values.iter().all(|&v| v == 0));
        assert_eq!(granule.coding.big_values, 0);
    }

    #[test]
    fn inner_loop_fits_even_with_no_bits() {
        let fs = SamplingFrequency::Hz48000;
        let granule = inner_loop(&tone_granule(), 0, BlockType::Normal, fs, None).unwrap();
        let bands = scalefactor_bands::long_bands(fs);
        assert_eq!(granule.coding.bit_count(&granule.values, bands), 0);
    }

    /// The last resort keeps the most lines that fit, though fewer may take
    /// more bits: values are coded in pairs, and `(12, 2)` takes fewer than
    /// `(12, 0)`.
    #[test]
    fn the_last_resort_keeps_the_most_lines_that_fit() {
        let fs = SamplingFrequency::Hz44100;
        let step = step_size(u8::MAX);
        let line = |value: f64| step * (value + 0.0946).powf(4.0 / 3.0);
        let mut xr = [0.0; GRANULE_LINES];
        xr[..3].copy_from_slice(&[line(12.0), line(2.0), line(12.0)]);
        let lines = Lines::new(&xr);
        let bands = scalefactor_bands::long_bands(fs);
        let bits = |magnitudes: &[i16; GRANULE_LINES]| {
            SpectrumCoding::count(magnitudes, BlockType::Normal, bands, fs)
                .choose()
                .1
        };
        let prefix = |end: usize| {
            let mut magnitudes = [0; GRANULE_LINES];
            magnitudes[..end].copy_from_slice(&[12, 2, 12][..end]);
            magnitudes
        };
        assert_eq!(lines.quantize(u8::MAX), Some(prefix(3)));
        let available = bits(&prefix(2));
        assert!(bits(&prefix(1)) > available && bits(&prefix(3)) > available);

        let step = truncated_step(&lines, available, BlockType::Normal, fs);
        assert_eq!(step.global_gain, u8::MAX);
        assert_eq!(step.magnitudes, prefix(2));
    }
}
