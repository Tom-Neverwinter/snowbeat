// Copyright (c) 2026 StayBlue
// SPDX-License-Identifier: MIT

//! Runs each channel's PCM through its filterbank granule by granule as it
//! arrives, has a [`Coding`] quantise each frame at the bitrate the rate
//! chooses, from the bit reservoir, and writes the frames.

use super::StreamConfig;
use super::coding::{CodedFrame, Coding, Filtered};
use super::layout::{FrameWriter, frame_contents, main_data_bits};
use crate::DELAY;
use crate::ancillary::AncillaryQueue;
use crate::granule::{BlockType, GRANULE_LINES, MAX_PART2_3_LENGTH};
use crate::header::{Bitrate, PaddingSchedule, Version};
use crate::rate::{MeanRateSchedule, StreamRate, VariableRate, VariableTarget};
use crate::reservoir::Reservoir;
use crate::{filterbank, rate, scalefactor_bands};
use chelys_core::__private::independent;
use chelys_core::FrameSink;
use std::num::NonZeroU32;

/// The PCM a [`FrameEncoder`] needs past a frame before coding it: two
/// granules, as a granule's block type depends on whether the granule after
/// it has an attack, and the filterbank needs the block type of the granule
/// after the one it filters.
const LOOK_AHEAD: usize = 2 * GRANULE_LINES;

/// How [`FrameEncoder`] chooses the bitrate of each frame.
enum Schedule {
    Constant(Bitrate, PaddingSchedule),
    Mean(MeanRateSchedule),
    Variable {
        /// The bitrates a frame may have, lowest first.
        bitrates: Vec<Bitrate>,
        /// The index in `bitrates` of the frame before.
        previous: usize,
    },
    Budget {
        /// The bitrates a frame may have, lowest first.
        bitrates: Vec<Bitrate>,
        budget: Budget,
    },
}

/// The budget the frames of a [`VariableTarget::Budget`] are coded from.
struct Budget {
    account: Reservoir,
    /// The main data bits of a frame at the budget's rate, which the
    /// account gains each frame, less its ancillary data.
    frame_bits: f64,
    /// The share of a bit the account is still owed.
    owed: f64,
    demand: Demand,
}

/// How far the noise of a stream's frames has run above their allowance,
/// which raises the bits its [`Budget`] gains each frame.
///
/// Spec gap: neither standard says how many bits a variable bitrate should
/// spend (see [`rate::search_variable`]). A budget alone gives every stream
/// alike, and the music whose frames need the most bits suffers most: at
/// 22.05 kHz in two channels, the tracks the variable bitrate by the noise
/// had given the most bits graded up to 0.68 lower at the same total size
/// (PEAQ, GstPEAQ 0.6.1, black box). A frame's excess, how far the noise of
/// its noisiest band runs above its allowance
/// ([`CodedFrame::excess`](super::coding::CodedFrame::excess)), averaged in
/// dB over a track's frames coded from the budget, follows the bits that
/// variable bitrate gave the track: over 51 tracks of nine kinds of music,
/// their correlation was 0.81 at 22.05 kHz and 0.76 at 44.1 kHz. So where
/// the mean runs above the level's typical excess (see
/// [`VariableTarget::Budget`]), the budget is doubled for each
/// [`DEMAND_DB_PER_DOUBLING`] above it, up to [`MOST_DEMAND`]. It is never
/// lowered: taken down as far for the tracks below the typical excess, at
/// 8 dB per doubling, the mean grade at 22.05 kHz fell by 0.077 at about the
/// same size, as those tracks lost more than the others gained. Of 3.5, 5,
/// 6 and 8 dB per doubling, with the typical excess as here or up to 1.5 dB
/// higher, all graded about as a budget alone of the same size; the tracks
/// that need the most bits gained about as much at 3.5, 5 and 6 dB, and
/// less at 8.
///
/// With the levels' budgets scaled so that each kept the mean size it had,
/// at level 80 at 44.1 kHz the mean grade moved by +0.002 in two channels,
/// the lowest grade rising from -0.420 to -0.287, and by -0.006 in one
/// channel (on 25 other tracks, +0.001 and -0.002). At
/// 22.05 kHz in two channels, at the budget of level 83 at 44.1 kHz, it
/// rose by 0.040 for 1.4% more bits, and the lowest grade from -2.64 to
/// -2.31; against the variable bitrate by the noise, of the same total
/// size, no track fell by more than 0.23 (see also
/// `calibration::lower_budget_scale`).
struct Demand {
    /// The mean excess of the frames below which the budget is not raised.
    typical_db: f64,
    /// The running mean of the frames' excess, in dB.
    mean_db: f64,
    /// The frames that [`Self::mean_db`] starts with, all at
    /// [`Self::typical_db`]: the first frame counted weighs
    /// `1 / (1 + first_weight)` in it.
    first_weight: f64,
    /// The least weight a frame counted has in [`Self::mean_db`].
    least_weight: f64,
    /// The frames with noise counted.
    frames: f64,
}

/// The rise in the frames' mean excess, in dB, that doubles the budget.
const DEMAND_DB_PER_DOUBLING: f64 = 6.0;

/// The most a [`Demand`] multiplies the budget by.
const MOST_DEMAND: f64 = 1.6;

/// The seconds of a stream's start that its mean excess is taken to have
/// at [`Demand::typical_db`].
const DEMAND_PRIOR_SECONDS: f64 = 2.6;

/// The seconds over which the mean excess follows the frames once the
/// frames counted, with the [`DEMAND_PRIOR_SECONDS`] it starts with, reach
/// that many seconds: each frame then weighs as one of that many. Frames
/// without noise are not counted.
const DEMAND_WINDOW_SECONDS: f64 = 30.0;

/// The largest excess, in dB, a frame counts with.
const MOST_EXCESS_DB: f64 = 20.0;

impl Demand {
    /// # Panics
    ///
    /// If `typical_db` is not finite, which would leave the budget empty.
    fn new(typical_db: f64, frames_per_second: f64) -> Self {
        assert!(
            typical_db.is_finite(),
            "the typical excess must be finite, not {typical_db}"
        );
        Self {
            typical_db,
            mean_db: typical_db,
            first_weight: DEMAND_PRIOR_SECONDS * frames_per_second,
            least_weight: 1.0 / (DEMAND_WINDOW_SECONDS * frames_per_second),
            frames: 0.0,
        }
    }

    /// What the budget's bits are multiplied by.
    fn scale(&self) -> f64 {
        2f64.powf((self.mean_db - self.typical_db) / DEMAND_DB_PER_DOUBLING)
            .clamp(1.0, MOST_DEMAND)
    }

    /// Counts a frame coded with `excess` (see
    /// [`CodedFrame::excess`](super::coding::CodedFrame::excess)); one
    /// without noise, as silence, is left out.
    fn frame_done(&mut self, excess: f64) {
        if excess <= 0.0 {
            return;
        }
        let db = (10.0 * excess.log10()).clamp(0.0, MOST_EXCESS_DB);
        self.frames += 1.0;
        let weight = (1.0 / (self.frames + self.first_weight)).max(self.least_weight);
        self.mean_db += weight * (db - self.mean_db);
    }
}

impl Budget {
    fn new(
        config: &StreamConfig,
        variable: VariableRate,
        bits_per_second: u32,
        typical_excess_db: f64,
    ) -> Self {
        let fs = config.sampling_frequency;
        let samples = fs.version().samples_per_frame() as f64;
        let frame_bytes = f64::from(bits_per_second) * samples / 8.0 / f64::from(fs.hz());
        // The header, CRC and side information, the same at every bitrate.
        let header = config.frame_header(variable.highest, false, false, false);
        let overhead = 8 * variable.highest.frame_len(fs, false) - main_data_bits(&header);
        Self {
            account: Reservoir::budget(frame_bytes.ceil() as usize, fs.version()),
            frame_bits: 8.0 * frame_bytes - overhead as f64,
            owed: 0.0,
            demand: Demand::new(typical_excess_db, f64::from(fs.hz()) / samples),
        }
    }

    /// The whole bits the account gains for a frame with `ancillary_bits`.
    fn next_frame_bits(&mut self, ancillary_bits: usize) -> usize {
        let frame_bits = self.demand.scale() * self.frame_bits;
        let bits = (frame_bits - ancillary_bits as f64).max(0.0) + self.owed;
        self.owed = bits.fract();
        bits as usize
    }
}

impl Schedule {
    fn new(config: &StreamConfig) -> Self {
        let fs = config.sampling_frequency;
        assert_eq!(
            config.rate.version(),
            fs.version(),
            "{:?} is not a rate of {fs:?}",
            config.rate
        );
        match config.rate {
            StreamRate::Constant(bitrate) => {
                Self::Constant(bitrate, PaddingSchedule::new(bitrate, fs))
            }
            StreamRate::Mean(mean) => Self::Mean(MeanRateSchedule::new(mean, fs)),
            StreamRate::Variable(variable) => match variable.target {
                VariableTarget::Noise { .. } => Self::Variable {
                    bitrates: variable.bitrates(),
                    previous: 0,
                },
                VariableTarget::Budget {
                    bits_per_second,
                    typical_excess_db,
                } => Self::Budget {
                    bitrates: variable.bitrates(),
                    budget: Budget::new(config, variable, bits_per_second, typical_excess_db),
                },
            },
        }
    }
}

/// A frame quantised at one bitrate, with the reservoir after it.
struct FrameAtBitrate {
    bitrate: Bitrate,
    padding: bool,
    coded: CodedFrame,
    main_data_begin: usize,
    /// The bits the granules share beyond their shares: of the frame's main
    /// data slot less its ancillary data, and of the reservoir where the
    /// frame drains it (see [`FrameEncoder::drains`]).
    unshared_bits: usize,
    reservoir: Reservoir,
}

/// Runs each channel through its filterbank granule by granule as its PCM
/// arrives, quantises each frame as `coding` does, and writes the frames.
pub(super) struct FrameEncoder<C: Coding> {
    pub(super) config: StreamConfig,
    pub(super) coding: C,
    /// The reservoir between frames.
    reservoir: Reservoir,
    /// One for each channel.
    filterbanks: Vec<filterbank::Filterbank>,
    schedule: Schedule,
    pub(super) writer: FrameWriter,
    /// The bytes the reservoir holds for the next frame.
    pub(super) reservoir_bytes: usize,
    /// Each channel's PCM from the first granule not yet filtered.
    pcm: Vec<Vec<f64>>,
    /// The samples each channel has been given.
    samples: u64,
    /// The length of each frame written.
    frame_lens: Vec<usize>,
    pub(super) ancillary: AncillaryQueue,
    /// For each channel, the block type and analysis of the granule after
    /// the next to be filtered.
    ahead: Vec<Option<(BlockType, C::Analysis)>>,
    /// About how many samples apart frames begin their main data in
    /// themselves (see [`Self::starts_independent`]).
    independent_period: Option<NonZeroU32>,
    /// What [`Self::quantize_budget`] did with each frame.
    #[cfg(test)]
    budget_log: Vec<BudgetFrame>,
}

/// A frame coded from a budget, as [`FrameEncoder::quantize_budget`] kept it.
#[cfg(test)]
#[derive(Debug)]
struct BudgetFrame {
    /// The bits the frame used, coded from the budget.
    used: usize,
    /// The bitrates the frame could have, and the bits each frame's slot
    /// and the bit reservoir would hold.
    bitrates: Vec<(Bitrate, usize)>,
    kept: Bitrate,
    /// The account after the frame, and its limit.
    account_bits: isize,
    account_limit: isize,
}

/// What a [`FrameEncoder`] wrote, once it has finished.
pub(super) struct Ended {
    /// The length of each frame.
    pub(super) frame_lens: Vec<usize>,
    /// The samples each channel was given.
    pub(super) samples: u64,
    /// The bits of ancillary data that the last frames had no room for.
    pub(super) ancillary_dropped: usize,
}

impl<C: Coding> FrameEncoder<C> {
    pub(super) fn new(config: StreamConfig, coding: C, reservoir: Reservoir) -> Self {
        let channels = config.mode.channels();
        Self {
            schedule: Schedule::new(&config),
            config,
            coding,
            reservoir,
            filterbanks: (0..channels)
                .map(|_| filterbank::Filterbank::new())
                .collect(),
            writer: FrameWriter::default(),
            reservoir_bytes: 0,
            pcm: vec![Vec::new(); channels],
            samples: 0,
            frame_lens: Vec::new(),
            ancillary: AncillaryQueue::default(),
            ahead: (0..channels).map(|_| None).collect(),
            independent_period: None,
            #[cfg(test)]
            budget_log: Vec::new(),
        }
    }

    pub(super) fn set_independent_period(&mut self, samples: NonZeroU32) {
        self.independent_period = Some(samples);
    }

    /// Whether the frame `index` begins its main data in itself: the first,
    /// and, with [`Self::independent_period`], the frame whose start is
    /// nearest each multiple of the period, the later where two are as
    /// near (see [`independent::starts_independent`]).
    pub(super) fn starts_independent(&self, index: u64) -> bool {
        independent::starts_independent(
            index,
            self.samples_per_frame() as u32,
            self.independent_period,
        )
    }

    /// Whether the frame being coded is the last before one that begins its
    /// main data in itself, and so leaves the reservoir empty.
    ///
    /// Spec reading: the bit reservoir of clause C.1.5.4.2.2 keeps what a
    /// granule leaves for the granules after it, as far as its limit allows,
    /// and leaves the rest as stuffing. Before a frame that is to be decoded
    /// without the bytes before it, it is to keep nothing, as
    /// `main_data_begin` may always be 0 (clause 2.4.3.4.3); rather than
    /// leave all it holds as stuffing, the frame before shares it between
    /// its granules with their own shares, `mean_bits` (clause C.1.5.3.4),
    /// where its coding takes from the reservoir. A granule may not use all
    /// of its share, as one that is silent, or at the most that
    /// `part2_3_length` allows; what the frame's granules leave is stuffing.
    /// At a variable bitrate by the noise, a frame of normal blocks is coded
    /// against a reservoir of its own (see [`Self::quantize_within`]), and
    /// with a budget every frame is coded against the budget (see
    /// [`Self::quantize_budget`]); those frames share nothing of the
    /// reservoir, and what it holds is stuffing. With a budget, only a frame
    /// that no bitrate holds, coded again at the highest, shares it.
    fn drains(&self) -> bool {
        self.starts_independent(self.frame_lens.len() as u64 + 1)
    }

    /// Codes the frames whose PCM, and the granule after it, have arrived,
    /// and gives `out` the frames that are final.
    pub(super) fn encode<O: FrameSink + ?Sized>(&mut self, channels: &[&[f64]], out: &mut O) {
        assert_eq!(channels.len(), self.pcm.len(), "one slice per channel");
        let len = channels[0].len();
        assert!(
            channels.iter().all(|c| c.len() == len),
            "every channel has the same number of samples"
        );
        for (pcm, samples) in self.pcm.iter_mut().zip(channels) {
            pcm.extend_from_slice(samples);
        }
        self.samples += len as u64;
        let frame_samples = self.samples_per_frame();
        let mut start = 0;
        while self.pcm[0].len() - start >= frame_samples + LOOK_AHEAD {
            self.encode_frame(start);
            start += frame_samples;
        }
        for pcm in &mut self.pcm {
            pcm.drain(..start);
        }
        self.writer.take_final(out);
    }

    /// Pads the input with silence to whole frames, at least [`DELAY`]
    /// samples past it, so that the decoded output holds all of the input,
    /// codes them, and gives `out` the frames left.
    pub(super) fn finish<O: FrameSink + ?Sized>(mut self, out: &mut O) -> Ended {
        let frame_samples = self.samples_per_frame();
        let frames = (self.samples + DELAY as u64).div_ceil(frame_samples as u64);
        // Few: the frames of the PCM held and of DELAY.
        let remaining = (frames - self.frame_lens.len() as u64) as usize;
        for pcm in &mut self.pcm {
            pcm.resize(remaining * frame_samples + LOOK_AHEAD, 0.0);
        }
        for frame in 0..remaining {
            self.encode_frame(frame * frame_samples);
        }
        self.writer.finish(out);
        Ended {
            frame_lens: self.frame_lens,
            samples: self.samples,
            ancillary_dropped: self.ancillary.pending(),
        }
    }

    pub(super) fn samples_per_frame(&self) -> usize {
        self.config.sampling_frequency.version().samples_per_frame()
    }

    /// Codes the frame whose PCM starts at `start` in [`Self::pcm`].
    fn encode_frame(&mut self, start: usize) {
        let Self {
            config,
            coding,
            filterbanks,
            pcm,
            ahead,
            ..
        } = self;
        let fs = config.sampling_frequency;
        let granule_pcm = |channel: usize, granule: usize| -> &[f64; GRANULE_LINES] {
            let from = start + granule * GRANULE_LINES;
            pcm[channel][from..from + GRANULE_LINES]
                .try_into()
                .expect("a granule of PCM")
        };
        if self.frame_lens.is_empty() {
            for granule in [0, 1] {
                coding.share_attacks(&|channel| granule_pcm(channel, granule));
                for (channel, ahead) in ahead.iter_mut().enumerate() {
                    *ahead = coding.look_ahead(channel, granule_pcm(channel, granule));
                    assert_eq!(ahead.is_none(), granule == 0);
                }
            }
        }
        let granules = fs.version().granules();
        let mut filtered: Vec<Vec<Filtered<C::Analysis>>> = (0..granules)
            .map(|gr| {
                coding.share_attacks(&|channel| granule_pcm(channel, gr + 2));
                (filterbanks.iter_mut().enumerate())
                    .map(|(channel, filterbank)| {
                        let next = coding.look_ahead(channel, granule_pcm(channel, gr + 2));
                        let next_type = next.as_ref().map(|(block_type, _)| *block_type);
                        let (block_type, analysis) = std::mem::replace(&mut ahead[channel], next)
                            .expect("the granule has been analysed");
                        let next_type = next_type.expect("the granule after has been analysed");
                        let xr =
                            filterbank.granule(granule_pcm(channel, gr), block_type, next_type);
                        let xr = match block_type {
                            BlockType::Short => scalefactor_bands::short_coding_order(&xr, fs),
                            BlockType::Mixed => scalefactor_bands::mixed_coding_order(&xr, fs),
                            _ => xr,
                        };
                        Filtered {
                            block_type,
                            analysis,
                            xr,
                        }
                    })
                    .collect()
            })
            .collect();
        coding.prepare(&mut filtered);
        let block_types: Vec<BlockType> = filtered.iter().flatten().map(|f| f.block_type).collect();
        let ancillary_bits = self.ancillary.next_frame_bits();
        let kept = match &mut self.schedule {
            Schedule::Constant(bitrate, padding) => {
                let (bitrate, padding) = (*bitrate, padding.next_padding());
                self.quantize_at(&filtered, bitrate, padding, true, ancillary_bits, false)
                    .expect("a frame coded in full")
            }
            Schedule::Mean(schedule) => {
                let (bitrate, padding) = schedule.next_frame();
                self.quantize_at(&filtered, bitrate, padding, true, ancillary_bits, false)
                    .expect("a frame coded in full")
            }
            Schedule::Budget { bitrates, .. } => {
                let mut bitrates = bitrates.clone();
                bitrates.truncate(self.useful_bitrates(&bitrates, ancillary_bits));
                self.quantize_budget(&filtered, &bitrates, ancillary_bits)
            }
            Schedule::Variable { bitrates, previous } => {
                // From the bitrate below the last frame's, at which most
                // frames within their allowance at the last frame's are
                // within it too (see `rate::search_variable`).
                let (mut bitrates, start) = (bitrates.clone(), previous.saturating_sub(1));
                bitrates.truncate(self.useful_bitrates(&bitrates, ancillary_bits));
                let start = start.min(bitrates.len() - 1);
                let once = (self.config.sampling_frequency.version() == Version::Mpeg1
                    && block_types.iter().all(|&b| b == BlockType::Normal))
                .then(|| self.quantize_within(&filtered, &bitrates, ancillary_bits))
                .flatten();
                let (index, kept) = once.unwrap_or_else(|| {
                    let highest = bitrates.len() - 1;
                    // The search keeps a frame that is not within its
                    // allowance only at the highest bitrate, so below it,
                    // coding stops once a frame is known not to be.
                    let (index, kept) = rate::search_variable(bitrates.len(), start, |index| {
                        let at = self.quantize_at(
                            &filtered,
                            bitrates[index],
                            false,
                            index == highest,
                            ancillary_bits,
                            index != highest,
                        );
                        let within =
                            (at.as_ref()).is_some_and(|at| at.coded.measured_excess() <= 1.0);
                        (at, within)
                    });
                    let kept =
                        kept.expect("a frame within its allowance or at the highest bitrate");
                    (index, kept)
                });
                if let Schedule::Variable { previous, .. } = &mut self.schedule {
                    *previous = index;
                }
                kept
            }
        };
        let FrameAtBitrate {
            bitrate,
            padding,
            coded,
            main_data_begin,
            unshared_bits,
            reservoir,
        } = kept;
        assert!(
            (coded.granules.iter().flatten())
                .map(|q| q.block_type)
                .eq(block_types),
            "the granules keep their block types"
        );
        let header =
            self.config
                .frame_header(bitrate, padding, coded.ms_stereo, coded.intensity_stereo);
        let (side_info, main_data) = frame_contents(
            &header,
            &coded.granules,
            main_data_begin,
            Some((&mut self.ancillary, ancillary_bits)),
        );
        self.writer.write(&header, &side_info, &main_data);
        self.reservoir = reservoir;
        self.reservoir_bytes = self.reservoir.end_frame(unshared_bits);
        if self.drains() {
            self.reservoir.empty();
            self.reservoir_bytes = 0;
        }
        self.writer.keep_unused(self.reservoir_bytes);
        self.frame_lens.push(header.frame_len());
    }

    /// How many of `bitrates`, lowest first, a frame at a variable bitrate
    /// is coded at: those up to the lowest whose main data slot, less
    /// `ancillary_bits`, holds [`MAX_PART2_3_LENGTH`] bits for every granule
    /// of every channel; or all of them if none does.
    ///
    /// Spec gap: neither standard says how to choose a frame's bitrate (see
    /// [`rate::search_variable`]). A granule of a channel has at most 4095
    /// bits, as `part2_3_length` has 12 (clause 2.4.1.7), and at that
    /// bitrate the slot alone gives every granule as many: above it no
    /// granule can be given more, and the rest of the slot goes to the bit
    /// reservoir, which keeps at most 511 bytes, as `main_data_begin` has 9
    /// bits, or 255 at the lower sampling frequencies, where it has 8; or it
    /// is stuffing. The search keeps a frame that is not within its
    /// allowance at the highest bitrate it tries, which is then this one.
    /// In one channel it is 256 kbit/s at 32 kHz, 128 at 16 kHz, 96 at
    /// 11.025 and 12 kHz and 64 at 8 kHz, and in two 128 at 8 kHz; at the
    /// other sampling frequencies and modes no bitrate of the table holds
    /// that much (at 44.1 kHz, 320 kbit/s gives one channel 8184 bits), and
    /// every bitrate is kept.
    ///
    /// At 8 kHz, where the bands fixed at zero (see
    /// [`fixed_at_zero`](scalefactor_bands::fixed_at_zero)) are within their
    /// allowance only at a fine step, many frames are not: over one minute
    /// of each of nine tracks, one of each kind of music, at level 100 in
    /// two channels, 28% of the frames were kept at 160 kbit/s, and the mean
    /// fell from 84.9 kbit/s to 78.9 with them at 128. Of the same tracks'
    /// streams at levels 0, 80 and 100 in one channel at 32 kHz, 6 of 27
    /// kept frames at 320 kbit/s, 1 to 7 each, at levels 80 and 100; at 256
    /// the frame after each but two took 64 to 80 kbit/s more, from the
    /// reservoir's smaller store, and the streams came out the same length
    /// to 288 bytes shorter. At 16 kHz none kept a frame above 128 kbit/s.
    /// Quiet tones at the edges of the subbands, whose allowance in some band
    /// no step met, kept 98% of their frames at the highest bitrate at every
    /// level; with the partitions converted to the bands at their own
    /// frequencies and the threshold in quiet as the least a band is allowed
    /// (see [`Masking::allowed_distortion`](crate::psychoacoustic::Masking::allowed_distortion)),
    /// they take 8 to 38 kbit/s. Since then, of one minute of each of
    /// those nine tracks at 32 kHz in one channel, 3 streams kept 4 frames
    /// at 256 kbit/s at level 80 and 5 kept 9 at level 100, none at 16 kHz,
    /// and at 8 kHz in two channels at level 100, 15% of the frames were
    /// kept at 128. Where no bitrate is dropped, at 44.1 and 48 kHz and
    /// in two channels at 32 and 16 kHz, those tracks and tones came out
    /// byte for byte as with every bitrate kept.
    fn useful_bitrates(&self, bitrates: &[Bitrate], ancillary_bits: usize) -> usize {
        let fs = self.config.sampling_frequency;
        let most = fs.version().granules() * self.pcm.len() * MAX_PART2_3_LENGTH;
        (bitrates.iter())
            .position(|&bitrate| {
                let header = self.config.frame_header(bitrate, false, false, false);
                main_data_bits(&header).saturating_sub(ancillary_bits) >= most
            })
            .map_or(bitrates.len(), |index| index + 1)
    }

    /// Quantises a frame once, each granule given all the bits it may have
    /// and free to leave any of them, and keeps it at the lowest of
    /// `bitrates` whose frame, with the bit reservoir, holds what it uses;
    /// with the index of that bitrate. `None` if the frame's noise is not
    /// within its allowance (see [`loops::excess`](crate::loops::excess)), or no frame holds it.
    ///
    /// Spec gap: neither standard says how to choose a frame's bitrate (see
    /// [`rate::search_variable`]). Coding a frame at each bitrate the search
    /// tries took about 3.3 codings of it, two thirds of them discarded.
    /// Given more bits than it needs, a granule's outer loop amplifies no
    /// band, and the saving search leaves it at the coarsest step at which
    /// every band is within its allowance (see
    /// [`loops::outer_loop`](crate::loops::outer_loop)): one
    /// band's noise is at its allowance and the rest below theirs, where a
    /// tight budget would have the loop shape the noise up to the allowance
    /// of more bands for fewer bits. Graded with PEAQ (GstPEAQ 0.6.1, black
    /// box) against the search, 22 tracks of pop music and 14 of rock, in
    /// stereo, came out 2.6% and 2.9% larger at 44.1 kHz and graded 0.048
    /// and 0.045 higher (their worst tracks 0.059 and 0.099), and 1.7% and
    /// 2.7% larger at 48 kHz for 0.045 and 0.046 (0.056 and 0.086); matched
    /// in size at 44.1 kHz, they graded 0.027 and 0.020 higher (0.024 and
    /// 0.069). Encoding took 37% less time. The bits a frame leaves beyond
    /// the reservoir's room are stuffing, under 0.05% of a stream's.
    ///
    /// Spec gap: frames with short, start or stop blocks, which spend all
    /// the bits they are given, keep the search, as do the lower sampling
    /// frequencies. There a frame has one granule and the highest bitrate
    /// is 160 kbit/s; coded once, streams came out 22% larger at 22.05 kHz
    /// and 39% at 11.025 kHz, and half the frames were not held at any
    /// bitrate.
    fn quantize_within(
        &mut self,
        frame: &[Vec<Filtered<C::Analysis>>],
        bitrates: &[Bitrate],
        ancillary_bits: usize,
    ) -> Option<(usize, FrameAtBitrate)> {
        let fs = self.config.sampling_frequency;
        let coded = self.coding.quantize(
            frame,
            MAX_PART2_3_LENGTH,
            &mut Reservoir::unbounded(),
            false,
            true,
        )?;
        let used: usize = (coded.granules.iter().flatten())
            .map(|granule| granule.bit_len())
            .sum();
        let slot_bits = |bitrate: Bitrate| {
            main_data_bits(&self.config.frame_header(bitrate, false, false, false))
                .checked_sub(ancillary_bits)
                .expect("the ancillary data fits in the frame")
        };
        let reservoir = |bitrate: Bitrate| self.reservoir.for_frame(bitrate.frame_len(fs, true));
        let index = (bitrates.iter())
            .position(|&bitrate| used <= 8 * reservoir(bitrate).bytes() + slot_bits(bitrate))?;
        let bitrate = bitrates[index];
        let (mut reservoir, slot_bits) = (reservoir(bitrate), slot_bits(bitrate));
        let main_data_begin = reservoir.bytes();
        let shares = frame.len() * self.pcm.len();
        let mean_bits = slot_bits / shares;
        for granule in coded.granules.iter().flatten() {
            reservoir.granule_done(mean_bits, granule.bit_len());
        }
        Some((
            index,
            FrameAtBitrate {
                bitrate,
                padding: false,
                coded,
                main_data_begin,
                unshared_bits: slot_bits - shares * mean_bits,
                reservoir,
            },
        ))
    }

    /// Quantises a frame once from the [`Budget`], as at a mean rate of its
    /// bits per second, and keeps it at the lowest of `bitrates` whose frame,
    /// with the bit reservoir, holds what it uses, or at the highest coded
    /// again from the reservoir as the frame finds it if none does.
    ///
    /// Spec gap: neither standard says how to choose a frame's bitrate (see
    /// [`rate::search_variable`]). The frame's granules are given the budget
    /// as at a mean rate its reservoir: their share of it, what it lends, and
    /// the noise offset its fill steers (see `quantize_frame` in
    /// `stream::coding::model`). What they leave goes to the budget, and
    /// beyond its room is dropped, rather than spent as at a mean rate: the
    /// frame then takes a lower bitrate.
    fn quantize_budget(
        &mut self,
        frame: &[Vec<Filtered<C::Analysis>>],
        bitrates: &[Bitrate],
        ancillary_bits: usize,
    ) -> FrameAtBitrate {
        let fs = self.config.sampling_frequency;
        let shares = frame.len() * self.pcm.len();
        let Schedule::Budget { budget, .. } = &mut self.schedule else {
            unreachable!("a budget")
        };
        let frame_bits = budget.next_frame_bits(ancillary_bits);
        let mut account = budget.account.clone();
        let coded = self
            .coding
            .quantize(
                frame,
                frame_bits / shares,
                &mut account.clone(),
                true,
                false,
            )
            .expect("a frame coded in full");
        let bit_lens = |coded: &CodedFrame| -> Vec<usize> {
            (coded.granules.iter().flatten())
                .map(|granule| granule.bit_len())
                .collect()
        };
        let lens = bit_lens(&coded);
        let used: usize = lens.iter().sum();
        let slot_bits = |bitrate: Bitrate| {
            main_data_bits(&self.config.frame_header(bitrate, false, false, false))
                .checked_sub(ancillary_bits)
                .expect("the ancillary data fits in the frame")
        };
        let reservoir = |bitrate: Bitrate| self.reservoir.for_frame(bitrate.frame_len(fs, true));
        let held = (bitrates.iter())
            .find(|&&bitrate| used <= 8 * reservoir(bitrate).bytes() + slot_bits(bitrate));
        #[cfg(test)]
        let logged = (
            used,
            (bitrates.iter())
                .map(|&bitrate| (bitrate, 8 * reservoir(bitrate).bytes() + slot_bits(bitrate)))
                .collect(),
        );
        let (kept, used) = match held {
            Some(&bitrate) => {
                let (mut reservoir, slot_bits) = (reservoir(bitrate), slot_bits(bitrate));
                let main_data_begin = reservoir.bytes();
                let mean_bits = slot_bits / shares;
                for &len in &lens {
                    reservoir.granule_done(mean_bits, len);
                }
                let kept = FrameAtBitrate {
                    bitrate,
                    padding: false,
                    coded,
                    main_data_begin,
                    unshared_bits: slot_bits - shares * mean_bits,
                    reservoir,
                };
                (kept, used)
            }
            None => {
                let highest = *bitrates.last().expect("a bitrate");
                let kept = (self.quantize_at(frame, highest, false, true, ancillary_bits, false))
                    .expect("a frame coded in full");
                let used = bit_lens(&kept.coded).iter().sum();
                (kept, used)
            }
        };
        account.credit(frame_bits as isize - used as isize);
        if let Schedule::Budget { budget, .. } = &mut self.schedule {
            budget.account = account;
            budget.demand.frame_done(kept.coded.measured_excess());
            #[cfg(test)]
            self.budget_log.push(BudgetFrame {
                used: logged.0,
                bitrates: logged.1,
                kept: kept.bitrate,
                account_bits: budget.account.bits(),
                account_limit: 8 * budget.account.max_bytes() as isize,
            });
        }
        kept
    }

    /// Quantises a frame at `bitrate`, with or without `padding`, from the
    /// reservoir as the frame finds it, trying intensity stereo if
    /// `intensity` is set and the mode allows it, with `ancillary_bits` of
    /// its main data slot kept for ancillary data; or `None` if `only_within`
    /// is set and the frame's noise is not within its allowance (see
    /// [`Coding::quantize`]).
    fn quantize_at(
        &mut self,
        frame: &[Vec<Filtered<C::Analysis>>],
        bitrate: Bitrate,
        padding: bool,
        intensity: bool,
        ancillary_bits: usize,
        only_within: bool,
    ) -> Option<FrameAtBitrate> {
        let fs = self.config.sampling_frequency;
        let reservoir = self.reservoir.for_frame(bitrate.frame_len(fs, true));
        let main_data_begin = reservoir.bytes();
        // mode_extension does not change the frame's length.
        let slot_bits = main_data_bits(&self.config.frame_header(bitrate, padding, false, false))
            .checked_sub(ancillary_bits)
            .expect("the ancillary data fits in the frame");
        // The bits the granules share: those of the slot, and before a frame
        // that begins its main data in itself, the reservoir's (see `drains`).
        let (mut reservoir, shared_bits) = match self.drains() {
            true => (reservoir.draining(), slot_bits + reservoir.drain()),
            false => (reservoir, slot_bits),
        };
        let shares = frame.len() * self.pcm.len();
        let mean_bits = shared_bits / shares;
        let coded =
            self.coding
                .quantize(frame, mean_bits, &mut reservoir, intensity, only_within)?;
        Some(FrameAtBitrate {
            bitrate,
            padding,
            coded,
            main_data_begin,
            unshared_bits: shared_bits - shares * mean_bits,
            reservoir,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::SamplingFrequency;
    use crate::stream::coding::ModelCoding;
    use crate::stream::{Flags, Mode};

    /// Two seconds each of silence, loud noise and a quiet tone, twice, in
    /// `channels` that differ.
    fn input(fs: SamplingFrequency, channels: usize) -> Vec<Vec<f64>> {
        let hz = f64::from(fs.hz());
        let mut seed = 5u64;
        let mut noise = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 11) as f64 / (1u64 << 52) as f64 - 1.0
        };
        let len = (12.0 * hz) as usize;
        (0..channels)
            .map(|channel| {
                (0..len)
                    .map(|t| {
                        let s = t as f64 / hz;
                        match (s / 2.0) as usize % 3 {
                            0 => 0.0,
                            1 => 0.6 * noise(),
                            _ => {
                                0.01 * (std::f64::consts::TAU
                                    * (440.0 + 110.0 * channel as f64)
                                    * s)
                                    .sin()
                            }
                        }
                    })
                    .collect()
            })
            .collect()
    }

    /// The budget's log of each frame of `input` coded at `rate`.
    fn budget_log(fs: SamplingFrequency, mode: Mode, rate: VariableRate) -> Vec<BudgetFrame> {
        let config = StreamConfig {
            rate: StreamRate::Variable(rate),
            sampling_frequency: fs,
            mode,
            crc_protected: false,
            flags: Flags::default(),
        };
        let coding = ModelCoding::new(&config);
        let reservoir = Reservoir::new(rate.lowest.frame_len(fs, true), fs.version());
        let mut encoder = FrameEncoder::new(config, coding, reservoir);
        let input = input(fs, mode.channels());
        let channels: Vec<&[f64]> = input.iter().map(Vec::as_slice).collect();
        encoder.encode(&channels, &mut Vec::new());
        std::mem::take(&mut encoder.budget_log)
    }

    fn budget(
        fs: SamplingFrequency,
        lowest: u32,
        highest: u32,
        kbps: u32,
        typical: f64,
    ) -> VariableRate {
        let at = |kbps| Bitrate::from_kbps(fs.version(), kbps).expect("a bitrate of the table");
        VariableRate {
            lowest: at(lowest),
            highest: at(highest),
            target: VariableTarget::Budget {
                bits_per_second: 1000 * kbps,
                typical_excess_db: typical,
            },
        }
    }

    const JOINT: Mode = Mode::JointStereo {
        intensity_stereo: false,
        ms_stereo: true,
    };

    /// Each frame coded from a budget is kept at the lowest bitrate whose
    /// slot, with the bit reservoir, holds what it used, and one that no
    /// bitrate holds at the highest; and the budget's account stays within
    /// its limit. Silence, noise and a quiet tone take bitrates from the
    /// lowest up, and the account empties and fills.
    #[test]
    fn a_budget_frame_takes_the_lowest_bitrate_that_holds_it() {
        let cases = [
            (
                SamplingFrequency::Hz44100,
                JOINT,
                budget(SamplingFrequency::Hz44100, 32, 320, 128, 4.5),
                false,
            ),
            (
                SamplingFrequency::Hz22050,
                Mode::SingleChannel,
                budget(SamplingFrequency::Hz22050, 8, 160, 48, 4.1),
                false,
            ),
            // A budget raised up to 1.6 times 64 kbit/s, whose noisy frames
            // no bitrate up to 64 kbit/s holds.
            (
                SamplingFrequency::Hz44100,
                JOINT,
                budget(SamplingFrequency::Hz44100, 32, 64, 64, 0.0),
                true,
            ),
        ];
        for (fs, mode, rate, falls_back) in cases {
            let log = budget_log(fs, mode, rate);
            let case = format!("{fs:?}, {rate:?}");
            assert!(!log.is_empty(), "{case}");
            for (index, frame) in log.iter().enumerate() {
                let held = frame
                    .bitrates
                    .iter()
                    .position(|&(_, holds)| frame.used <= holds);
                let expected = match held {
                    Some(held) => frame.bitrates[held].0,
                    None => frame.bitrates.last().expect("a bitrate").0,
                };
                assert_eq!(frame.kept, expected, "{case}, frame {index}: {frame:?}");
                assert!(
                    (0..=frame.account_limit).contains(&frame.account_bits),
                    "{case}, frame {index}: {frame:?}"
                );
            }
            let mut kept: Vec<_> = log
                .iter()
                .map(|frame| frame.kept.bits_per_second())
                .collect();
            kept.sort_unstable();
            kept.dedup();
            assert!(
                kept.len() >= 2 + usize::from(!falls_back)
                    && kept[0] == rate.lowest.bits_per_second(),
                "{case}: {kept:?}"
            );
            let fell_back = log
                .iter()
                .filter(|frame| frame.bitrates.iter().all(|&(_, holds)| frame.used > holds))
                .count();
            assert_eq!(fell_back > 0, falls_back, "{case}: {fell_back} frames");
            let (empty, full) = (
                log.iter().any(|frame| frame.account_bits < 8 * 8),
                log.iter()
                    .any(|frame| frame.account_bits > frame.account_limit - 8 * 8),
            );
            assert!(empty && full, "{case}");
        }
    }

    #[test]
    #[should_panic(expected = "the typical excess must be finite")]
    fn a_budget_refuses_a_typical_excess_that_is_not_finite() {
        Demand::new(f64::NAN, 38.28125);
    }
}
