// Symphonia
// Copyright (c) 2019-2022 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use symphonia_core::errors::{decode_error, Result};
use symphonia_core::io::vlc::{Codebook, CodebookEntry, Entry16x16};

use crate::common::FrameHeader;

use super::{codebooks, common::*, GranuleChannel};

use std::cmp::min;
use std::convert::TryInto;
use std::f64;

use lazy_static::lazy_static;

use log::debug;

lazy_static! {
    /// Lookup table for computing x(i) = s(i)^(4/3) where s(i) is a decoded Huffman sample. The
    /// value of s(i) is bound between 0..8207.
    static ref REQUANTIZE_POW43: [f32; 8207] = {
        // It is wasteful to initialize to 0.. however, Symphonia policy is to limit unsafe code to
        // only symphonia-core.
        //
        // TODO: Implement generic lookup table initialization in the core library.
        let mut pow43 = [0f32; 8207];
        for (i, pow43) in pow43.iter_mut().enumerate() {
            *pow43 = f32::powf(i as f32, 4.0 / 3.0);
        }
        pow43
    };
}

/// Snowbeat patch: the exponents [`pow2_quarter`] can be asked for are above this and at most 45.
const POW2_LOWEST: i32 = -210 - 8 * 7 - 255;

lazy_static! {
    /// Snowbeat patch: 2^(0.25 * i) for each `i` from `POW2_LOWEST` on.
    static ref POW2_QUARTER: Vec<f32> =
        (POW2_LOWEST..=45).map(|i| f64::powf(2.0, 0.25 * f64::from(i)) as f32).collect();

    /// Snowbeat patch: for each codebook (the two of count1 last), what the next `DIRECT_BITS` bits decode to: the value
    /// times 256 and the length of its code, or 0 for a longer code.
    static ref DIRECT: Vec<[u16; 1 << DIRECT_BITS]> = codebooks::CODEBOOK_TABLES
        .iter()
        .chain(codebooks::QUADS_CODEBOOK_TABLE.iter())
        .map(|codebook| {
            std::array::from_fn(|next| {
                if codebook.is_empty() {
                    return 0;
                }
                let (value, len) = walk(codebook, (next as u64) << (64 - DIRECT_BITS));
                if len <= DIRECT_BITS && value <= 0xff { value << 8 | len as u16 } else { 0 }
            })
        })
        .collect();
}

const DIRECT_BITS: u32 = 9;

/// Snowbeat patch: decodes one code from the top of `bits`, step by step through the codebook: its value and length.
fn walk(codebook: &Codebook<Entry16x16>, mut bits: u64) -> (u16, u32) {
    let mut block_len = codebook.init_block_len;
    let mut entry = codebook.table[(bits >> (u64::BITS - block_len)) as usize + 1];
    let mut len = 0;
    while entry.is_jump() {
        len += block_len;
        bits <<= block_len;
        block_len = entry.jump_len();
        entry = codebook.table[entry.jump_offset() + (bits >> (u64::BITS - block_len)) as usize];
    }
    (entry.value(), len + entry.value_len())
}

/// Snowbeat patch: the bits of the main data, topped up to at least 56 at a time, which is enough for a whole code with
/// its two long values and signs (47).
struct Bits<'a> {
    data: &'a [u8],
    next: usize,
    /// The next bits, from the top.
    bits: u64,
    /// How many of them there are. Goes below 0 when more is taken than the data had.
    have: i32,
}

impl Bits<'_> {
    #[inline(always)]
    fn fill(&mut self) {
        if let Some(b) = self.data.get(self.next..self.next + 8) {
            // whole bytes only; what is read beyond them is read again, the same, next time
            let have = self.have as u32;
            self.bits |= u64::from_be_bytes(b.try_into().unwrap()) >> have;
            self.next += ((63 - have) / 8) as usize;
            self.have |= 56;
        }
        else {
            while (0..=56).contains(&self.have) && self.next < self.data.len() {
                self.bits |= u64::from(self.data[self.next]) << (56 - self.have);
                self.next += 1;
                self.have += 8;
            }
        }
    }

    #[inline(always)]
    fn skip(&mut self, n: u32) {
        self.bits <<= n;
        self.have -= n as i32;
    }

    /// The next `n` bits, 1 to 32.
    #[inline(always)]
    fn take(&mut self, n: u32) -> u32 {
        let x = (self.bits >> (64 - n)) as u32;
        self.skip(n);
        x
    }

    /// One code of `codebook`, whose short codes are in `direct`.
    #[inline(always)]
    fn code(&mut self, codebook: &Codebook<Entry16x16>, direct: &[u16; 1 << DIRECT_BITS]) -> u16 {
        let d = direct[(self.bits >> (64 - DIRECT_BITS)) as usize];
        let (value, len) = if d != 0 { (d >> 8, u32::from(d & 0xff)) } else { walk(codebook, self.bits) };
        self.skip(len);
        value
    }

    /// `x` with the sign the next bit gives it; 0 has none.
    #[inline(always)]
    fn signed(&mut self, x: f32, not_zero: bool) -> f32 {
        let n = u32::from(not_zero);
        let sign = (self.bits >> 63) as u32 & n;
        self.skip(n);
        f32::from_bits(x.to_bits() | sign << 31)
    }
}

/// Zero a sample buffer.
#[inline(always)]
pub(super) fn zero(buf: &mut [f32; 576]) {
    buf.fill(0.0);
}

/// Reads the Huffman coded spectral samples for a given channel in a granule from a `BitStream`
/// into a provided sample buffer. Returns the number of decoded samples (the starting index of the
/// rzero partition).
///
/// Note, each spectral sample is raised to the (4/3)-rd power. This is not actually part of the
/// Huffman decoding process, but, by converting the integer sample to floating point here we don't
/// need to do pointless casting or use an extra buffer.
///
/// Snowbeat patch: reads `main_data` from bit `start` on, by itself.
pub(super) fn read_huffman_samples(
    main_data: &[u8],
    start: usize,
    channel: &GranuleChannel,
    part3_bits: u32,
    buf: &mut [f32; 576],
) -> Result<usize> {
    // If there are no Huffman code bits, zero all samples and return immediately.
    if part3_bits == 0 {
        buf.fill(0.0);
        return Ok(0);
    }

    // Dereference the POW43 table once per granule since there is a tiny overhead each time a
    // lazy_static is dereferenced that should be amortized over as many samples as possible.
    let pow43_table: &[f32; 8207] = &REQUANTIZE_POW43;

    let mut bs = Bits { data: main_data, next: start / 8, bits: 0, have: 0 };
    bs.fill();
    bs.skip(start as u32 % 8);
    let overrun = || decode_error("mpa: huffman decode overrun");

    // Where the reader stands, and where the codes of this channel end.
    let end = start + part3_bits as usize;
    let at = |bs: &Bits<'_>| (8 * bs.next as i64 - i64::from(bs.have)) as usize;
    let mut i = 0;

    // There are two samples per big_value, therefore multiply big_values by 2 to get number of
    // samples in the big_value partition.
    let big_values_len = 2 * channel.big_values as usize;

    // There are up-to 3 regions in the big_value partition. Determine the sample index denoting the
    // end of each region (non-inclusive). Clamp to the end of the big_values partition.
    let regions: [usize; 3] = [
        min(channel.region1_start, big_values_len),
        min(channel.region2_start, big_values_len),
        min(576, big_values_len),
    ];

    // Iterate over each region in big_values.
    for (region_idx, region_end) in regions.iter().enumerate() {
        // Select the Huffman table based on the region's table select value.
        let table_select = channel.table_select[region_idx] as usize;

        // Tables 0..16 are all unique, while tables 16..24 and 24..32 each use one table but
        // differ in the number of linbits to use.
        let codebook = match table_select {
            0..=15 => &codebooks::CODEBOOK_TABLES[table_select],
            16..=23 => &codebooks::CODEBOOK_TABLES[16],
            24..=31 => &codebooks::CODEBOOK_TABLES[17],
            _ => unreachable!(),
        };

        let linbits = codebooks::CODEBOOK_LINBITS[table_select];

        // If the table for a region is empty, fill the region with zeros and move on to the next
        // region.
        if codebook.is_empty() {
            while i < *region_end {
                buf[i] = 0.0;
                i += 1;
                buf[i] = 0.0;
                i += 1;
            }
            continue;
        }

        // Otherwise, read the big_values.
        let direct = &DIRECT[match table_select {
            0..=15 => table_select,
            16..=23 => 16,
            _ => 17,
        }];
        while i < *region_end && at(&bs) < end {
            bs.fill();
            // In the big_values partition, each Huffman code decodes to two sample, x and y. Each
            // sample being 4-bits long.
            let value = bs.code(codebook, direct) as usize;

            // If a sample is saturated (it is at the maximum possible value), and the table specifies
            // linbits, then read linbits more bits and add it to the sample. If it isn't 0, the next
            // bit is the sign bit. The value of the sample is raised to the (4/3) power.
            for (k, mut x) in [value >> 4, value & 0xf].into_iter().enumerate() {
                if x == 15 && linbits > 0 {
                    x += bs.take(linbits) as usize;
                }
                buf[i + k] = bs.signed(pow43_table[x], x > 0);
            }
            if bs.have < 0 {
                return overrun();
            }
            i += 2;
        }
    }

    let count1 = usize::from(channel.count1table_select);
    let count1_codebook = &codebooks::QUADS_CODEBOOK_TABLE[count1];
    let direct = &DIRECT[codebooks::CODEBOOK_TABLES.len() + count1];

    // Read the count1 partition.
    while i <= 572 && at(&bs) < end {
        bs.fill();
        // In the count1 partition, each Huffman code decodes to 4 samples: v, w, x, and y.
        // Each sample is 1-bit long (1 or 0).
        //
        // For each 1-bit sample, if it is 0, then the dequantized sample value is 0 as well. If
        // the 1-bit sample is 1, then a sign bit is read. The dequantized sample is then either
        // +/-1.0 depending on the sign bit.
        let value = bs.code(count1_codebook, direct);
        for (k, x) in buf[i..i + 4].iter_mut().enumerate() {
            let one = value & (8 >> k) != 0;
            *x = bs.signed(if one { 1.0 } else { 0.0 }, one);
        }
        if bs.have < 0 {
            return overrun();
        }
        i += 4;
    }

    let bits_read = at(&bs) - start;
    let part3_bits = part3_bits as usize;

    // Ignore any extra "stuffing" bits.
    if bits_read < part3_bits {
        if end > 8 * main_data.len() {
            return overrun();
        }
    }
    // Word on the street is that some encoders are poor at "stuffing" bits, resulting in part3_len
    // being ever so slightly too large. This causes the Huffman decode loop to decode the next few
    // bits as spectral samples. However, these bits are actually random data and are not real
    // samples, therefore, undo them! The caller will be reponsible for re-aligning the bitstream
    // reader. Candy Pop confirms this.
    else if bits_read > part3_bits && i > big_values_len {
        debug!("count1 overrun, malformed bitstream");
        i -= 4;
    }
    else if bits_read > part3_bits {
        // It seems that most other decoders don't undo overruns of the big values. We'll just print
        // a message for now.
        debug!("big_values overrun, malformed bitstream");
    }

    // The final partition after the count1 partition is the rzero partition. Samples in this
    // partition are all 0.
    buf[i..].fill(0.0);

    Ok(i)
}

/// Requantize long block samples in `buf`.
fn requantize_long(channel: &GranuleChannel, bands: &[usize], buf: &mut [f32; 576]) {
    // For long blocks dequantization and scaling is governed by the following equation:
    //
    //                     xr(i) = s(i)^(4/3) * 2^(0.25*A) * 2^(-B)
    // where:
    //       s(i) is the decoded Huffman sample
    //      xr(i) is the dequantized sample
    // and:
    //      A = global_gain[gr] - 210
    //      B = scalefac_multiplier * (scalefacs[gr][ch][sfb] + (preflag[gr] * pretab[sfb]))
    //
    // Note: The samples in buf are the result of s(i)^(4/3) for each sample i.
    debug_assert!(bands.len() <= 23);

    // The preemphasis table is from table B.6 in ISO/IEC 11172-3.
    const PRE_EMPHASIS: [u8; 22] =
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 3, 2, 0];

    // Calculate A, it is constant for the entire requantization.
    let a = i32::from(channel.global_gain) - 210;

    let scalefac_shift = if channel.scalefac_scale { 2 } else { 1 };

    // Requantize each scale-factor band in buf.
    for (i, (start, end)) in bands.iter().zip(&bands[1..]).enumerate() {
        // Do not requantize bands starting after the rzero sample since all samples from there on
        // are 0.
        if *start >= channel.rzero {
            break;
        }

        // Lookup the pre-emphasis amount if required.
        let pre_emphasis = if channel.preflag { PRE_EMPHASIS[i] } else { 0 };

        // Calculate B.
        let b = i32::from((channel.scalefacs[i] + pre_emphasis) << scalefac_shift);

        // Calculate 2^(0.25*A) * 2^(-B). This can be rewritten as 2^{ 0.25 * (A - 4 * B) }.
        // Since scalefac_shift was multiplies by 4 above, the final equation becomes
        // 2^{ 0.25 * (A - B) }.
        let pow2ab = POW2_QUARTER[(a - b - POW2_LOWEST) as usize];

        // Calculate the ending sample index for the scale-factor band, clamping it to the length of
        // the sample buffer.
        let band_end = min(*end, channel.rzero);

        // The sample buffer contains s(i)^(4/3), now multiply in 2^(0.25*A) * 2^(-B) to get xr(i).
        for sample in &mut buf[*start..band_end] {
            *sample *= pow2ab;
        }
    }
}

/// Requantize short block samples in `buf` starting at scale-factor band `sfb_init`.
fn requantize_short(
    channel: &GranuleChannel,
    bands: &[usize],
    switch: usize,
    buf: &mut [f32; 576],
) {
    // For short blocks dequantization and scaling is governed by the following equation:
    //
    //                     xr(i) = s(i)^(4/3) * 2^(0.25*A) * 2^(-B)
    // where:
    //       s(i) is the decoded Huffman sample
    //      xr(i) is the dequantized sample
    // and:
    //      A = global_gain[gr] - 210 - (8 * subblock_gain[gr][win])
    //      B = scalefac_multiplier * scalefacs[gr][ch][sfb][win]
    //
    // Note: The samples in buf are the result of s(i)^(4/3) for each sample i.
    debug_assert!(bands.len() <= 40);

    // Calculate the window-independant part of A: global_gain[gr] - 210.
    let gain = i32::from(channel.global_gain) - 210;

    // Calculate A for each window.
    let a = [
        gain - 8 * i32::from(channel.subblock_gain[0]),
        gain - 8 * i32::from(channel.subblock_gain[1]),
        gain - 8 * i32::from(channel.subblock_gain[2]),
    ];

    // Likweise, the scalefac_multiplier is constant for the granule. The actual scale is multiplied
    // by 4 to combine the two pow2 operations into one by adding the exponents. The sum of the
    // exponent is multiplied by 0.25 so B must be multiplied by 4 to counter the quartering. A
    // bitshift operation is used for the actual multiplication, so scalefac_multiplier is named
    // scalefac_shift in this case.
    let scalefac_shift = if channel.scalefac_scale { 2 } else { 1 };

    for (i, (start, end)) in bands.iter().zip(&bands[1..]).enumerate() {
        // Do not requantize bands starting after the rzero sample since all samples from there on
        // are 0.
        if *start >= channel.rzero {
            break;
        }

        // Calculate B.
        let b = i32::from(channel.scalefacs[switch + i] << scalefac_shift);

        // Calculate 2^(0.25*A) * 2^(-B). This can be rewritten as 2^{ 0.25 * (A - 4 * B) }.
        // Since scalefac_shift multiplies by 4 above, the final equation becomes
        // 2^{ 0.25 * (A - B) }.
        let pow2ab = POW2_QUARTER[(a[i % 3] - b - POW2_LOWEST) as usize];

        // Clamp the ending sample index to the rzero sample index. Since samples starting from
        // rzero are 0, there is no point in requantizing them.
        let win_end = min(*end, channel.rzero);

        // The sample buffer contains s(i)^(4/3), now multiply in 2^(0.25*A) * 2^(-B) to get
        // xr(i).
        for sample in &mut buf[*start..win_end] {
            *sample *= pow2ab;
        }
    }
}

/// Requantize samples in `buf` regardless of block type.
pub(super) fn requantize(header: &FrameHeader, channel: &GranuleChannel, buf: &mut [f32; 576]) {
    match channel.block_type {
        BlockType::Short { is_mixed: false } => {
            requantize_short(channel, &SFB_SHORT_BANDS[header.sample_rate_idx], 0, buf);
        }
        BlockType::Short { is_mixed: true } => {
            // A mixed block is a combination of a long block and short blocks. The first few scale
            // factor bands, and thus samples, belong to a single long block, while the remaining
            // bands and samples belong to short blocks. Therefore, requantization for mixed blocks
            // can be decomposed into short and long block requantizations.
            //
            // As per ISO/IEC 11172-3, the short scale factor band at which the long block ends and
            // the short blocks begin is denoted by switch_point_s.
            let bands = SFB_MIXED_BANDS[header.sample_rate_idx];
            let switch = SFB_MIXED_SWITCH_POINT[header.sample_rate_idx];

            // Snowbeat patch: `switch` too, the end of the last long band, which was left at full volume.
            requantize_long(channel, &bands[..=switch], buf);
            requantize_short(channel, &bands[switch..], switch, buf);
        }
        _ => {
            requantize_long(channel, &SFB_LONG_BANDS[header.sample_rate_idx], buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Snowbeat patch: every sample of a mixed block is scaled; the end of its long part (30..36) was not.
    #[test]
    fn mixed_block_is_scaled_all_over() {
        for bands in 0..SFB_MIXED_BANDS.len() {
            let mut channel = GranuleChannel::default();
            (channel.block_type, channel.rzero) = (BlockType::Short { is_mixed: true }, 576);
            channel.global_gain = 210 - 40;
            let (switch, bands) = (SFB_MIXED_SWITCH_POINT[bands], SFB_MIXED_BANDS[bands]);
            let mut buf = [1.0; 576];
            requantize_long(&channel, &bands[..=switch], &mut buf);
            requantize_short(&channel, &bands[switch..], switch, &mut buf);
            assert!(buf.iter().all(|&x| x == 2f32.powi(-10)), "{buf:?}");
        }
    }
}
