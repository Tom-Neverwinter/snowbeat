// Copyright (c) 2026 StayBlue
// SPDX-License-Identifier: MIT

//! What an [`Encoder`](super::Encoder) is asked for, and its checks: a
//! [`Config`] is lowered to the stream's configuration only if every frame
//! the encoder could write is one the standard allows.

use std::fmt;
use std::num::NonZeroU32;

use super::calibration;
use super::header::{Bitrate, Flags, Mode, SamplingFrequency};
use super::rate::{self, MeanRate, VariableRate, VariableTarget};
use super::stream::{StreamConfig, max_ancillary_bits};

/// The sample rates the encoder takes, in Hz: those of MPEG-1, those of the
/// lower sampling frequencies of ISO/IEC 13818-3, and those of MPEG-2.5.
pub const SAMPLE_RATES: [u32; 9] = [
    32_000, 44_100, 48_000, 16_000, 22_050, 24_000, 8_000, 11_025, 12_000,
];

/// The bitrates a frame may have at `sample_rate`, in kbit/s, lowest first:
/// those of [`Rate::Constant`] and the bounds of [`Rate::Quality`] and
/// [`Rate::Variable`]. `None` if the sample rate is not one of
/// [`SAMPLE_RATES`].
pub fn bitrates(sample_rate: u32) -> Option<&'static [u32]> {
    sampling_frequency(sample_rate).map(|fs| fs.version().table_kbps())
}

fn sampling_frequency(sample_rate: u32) -> Option<SamplingFrequency> {
    SamplingFrequency::ALL
        .into_iter()
        .find(|fs| fs.hz() == sample_rate)
}

/// How the channels are coded, and with them how many there are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelMode {
    Mono,
    /// Two channels, coded as left and right throughout.
    Stereo,
    /// Two channels, each frame coded as left and right or with the tools
    /// allowed here, as suits the frame (Annex G.2).
    JointStereo {
        /// The encoder may code a frame as the sum and difference of its
        /// channels, where it estimates that to take about as few bits as
        /// left and right, or fewer.
        ms_stereo: bool,
        /// The encoder may code the upper bands of a frame short of bits
        /// by the level of each channel alone, giving up their fine
        /// structure there: a trade for low bitrates.
        intensity_stereo: bool,
    },
    /// Two channels with independent programmes, such as two languages,
    /// coded as left and right throughout (clause 2.1.52).
    DualChannel,
}

impl ChannelMode {
    pub fn channels(self) -> usize {
        match self {
            Self::Mono => 1,
            _ => 2,
        }
    }

    fn mode(self) -> Mode {
        match self {
            Self::Mono => Mode::SingleChannel,
            Self::Stereo => Mode::Stereo,
            Self::JointStereo {
                ms_stereo,
                intensity_stereo,
            } => Mode::JointStereo {
                intensity_stereo,
                ms_stereo,
            },
            Self::DualChannel => Mode::DualChannel,
        }
    }
}

/// How each frame's bitrate is chosen (clause 2.4.2.3).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Rate {
    /// Every frame at one of the [`bitrates`] of the sample rate.
    Constant { kbps: u32 },
    /// A mean bitrate between the lowest and the highest of the
    /// [`bitrates`], kept by switching between the two nearest to it.
    Mean { bits_per_second: u32 },
    /// Each frame at the lowest bitrate, from `min_kbps` to `max_kbps`, that
    /// holds it coded as at a mean bitrate of the budget of `level`: a level
    /// of the [`quality`](crate::quality) scale that chelys's encoders
    /// share, from 0 to [`MAX_LEVEL`](crate::quality::MAX_LEVEL), higher for
    /// better quality. What a frame's granules leave of the budget goes to
    /// later frames as far as a mean rate's bit reservoir would hold it, and
    /// beyond that is not spent: frames that need fewer bits, such as quiet
    /// ones, take lower bitrates.
    ///
    /// The budget is the bits per line of each channel the level maps to in
    /// the stream's channels, within `min_kbps` and `max_kbps`, chosen so
    /// that at 44.1 kHz, in one channel and in two, a level gives about the
    /// quality the scale says; level 100, the best of the scale, lies above
    /// it. The other sampling frequencies from 32 kHz up take the budgets of
    /// 44.1 kHz, and the lower ones slightly larger ones, so that there a
    /// level gives the scale's quality only roughly: near it at 48 kHz, as
    /// measured in two channels at level 80, and expected to be near it at
    /// 32 kHz, though not measured there, and far below it at the lower
    /// sampling frequencies, where a higher level still spends more bits. MPEG-2.5 keeps [`Rate::Variable`], in the
    /// stream's channels, at the noise offset each level was given at
    /// 44.1 kHz, whose quality at MPEG-2.5's sampling frequencies has not
    /// been measured.
    //
    // The budgets are calibrated with PEAQ at 44.1 kHz in one channel and
    // in two (see `calibration`). At 48 kHz in two channels level 80 grades
    // -0.07, for the scale's -0.12; 32 kHz has not been measured. At the
    // lower sampling frequencies PEAQ grades every stream far lower.
    // MPEG-2.5, which PEAQ cannot grade, keeps the noise offset each level
    // was calibrated at before its budget.
    Quality {
        level: u8,
        /// One of the [`bitrates`]; `None` for the lowest.
        min_kbps: Option<u32>,
        /// One of the [`bitrates`]; `None` for the highest.
        max_kbps: Option<u32>,
    },
    /// Each frame at the lowest bitrate, from `min_kbps` to `max_kbps`, at
    /// which the quantisation noise of every band stays within what the
    /// psychoacoustic model allows it, raised by `noise_offset_db`.
    ///
    /// The offset scales the noise each band is allowed by
    /// `10^(noise_offset_db / 10)`: above 0 it allows more noise and gives
    /// smaller frames, below 0 less. 0 is Annex C's encoding process,
    /// which takes the model's allowance as it is; listeners need less
    /// than that.
    Variable {
        /// One of the [`bitrates`]; `None` for the lowest.
        min_kbps: Option<u32>,
        /// One of the [`bitrates`]; `None` for the highest.
        max_kbps: Option<u32>,
        noise_offset_db: f64,
    },
    /// Every frame at a bitrate of free format, which need not be one of
    /// the [`bitrates`]: for links of a fixed capacity. Not every decoder
    /// decodes it.
    Free { bits_per_second: u32 },
}

/// What to encode, and how: the sample rate, channels and rate, and options
/// set by the methods that take and return it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    sample_rate: u32,
    mode: ChannelMode,
    rate: Rate,
    crc: bool,
    info_tag: bool,
    mixed_blocks: bool,
    flags: Flags,
    ancillary_bits_per_frame: usize,
    independent_frames_every: Option<NonZeroU32>,
}

impl Config {
    /// A configuration with every option off. [`Encoder::new`] checks it.
    ///
    /// [`Encoder::new`]: super::Encoder::new
    pub fn new(sample_rate: u32, mode: ChannelMode, rate: Rate) -> Self {
        Self {
            sample_rate,
            mode,
            rate,
            crc: false,
            info_tag: false,
            mixed_blocks: false,
            flags: Flags::default(),
            ancillary_bits_per_frame: 0,
            independent_frames_every: None,
        }
    }

    /// Protects each frame's header and side information with a CRC-16
    /// check word.
    pub fn crc(mut self, on: bool) -> Self {
        self.crc = on;
        self
    }

    /// Starts the stream with a frame for a Xing/Info tag: the stream's
    /// length, a table to seek by, and the samples to trim at its start and
    /// end, which make the decoded output the input exactly for decoders
    /// that apply them.
    ///
    /// The tag names LAME as its encoder ("LAME3.100"), not chelys, as some
    /// decoders, such as FFmpeg and the players built on it, trim the
    /// samples only for the encoders they know.
    ///
    /// The tag is known only once the stream has ended, so its frame is
    /// given first as a placeholder, a silent frame that decoders play as
    /// such, and [`Finished::info_tag`] gives the frame to write over it:
    /// ask for the tag only where the start of the stream can be rewritten.
    /// [`Encoder::info_tag_len`] gives its length. A stream in free format
    /// whose frames are too short for the tag has none.
    ///
    /// [`Finished::info_tag`]: super::Finished::info_tag
    /// [`Encoder::info_tag_len`]: super::Encoder::info_tag_len
    pub fn info_tag(mut self, on: bool) -> Self {
        self.info_tag = on;
        self
    }

    /// Where an attack switches to short blocks, keeps the normal block in
    /// the two lowest subbands, for their frequency resolution (clause
    /// 2.4.2.7). Frames with them are not coded in intensity stereo. Not at
    /// 8 kHz.
    pub fn mixed_blocks(mut self, on: bool) -> Self {
        self.mixed_blocks = on;
        self
    }

    /// Marks the stream as copyright protected.
    pub fn copyright(mut self, on: bool) -> Self {
        self.flags.copyright = on;
        self
    }

    /// Marks the stream as an original rather than a copy.
    pub fn original(mut self, on: bool) -> Self {
        self.flags.original = on;
        self
    }

    /// Sets each frame's bit for private use.
    pub fn private_bit(mut self, on: bool) -> Self {
        self.flags.private = on;
        self
    }

    /// Gives each frame up to `bits` bits of ancillary data, from the bytes
    /// queued with [`Encoder::push_ancillary`], after its audio, which then
    /// has as many bits fewer (clause C.1.5.3.6). A frame with less data
    /// queued keeps the rest for audio. At most as many as the shortest
    /// frame of the stream holds.
    ///
    /// As the standard leaves the bits "user definable" (clause 2.4.2.8),
    /// a reader cannot tell the queued bits from the zeros after them by
    /// the stream alone, and the data needs a framing of its own. Nor is it
    /// kept from imitating a syncword.
    ///
    /// [`Encoder::push_ancillary`]: super::Encoder::push_ancillary
    pub fn ancillary_bits_per_frame(mut self, bits: usize) -> Self {
        self.ancillary_bits_per_frame = bits;
        self
    }

    /// Has a frame begin its main data in itself, with a `main_data_begin`
    /// of 0, about every `samples` samples of each channel, so that it and
    /// the frames after it can be decoded without the bytes before it, as
    /// where a stream is cut into segments that a decoder may start at.
    /// `None`, the default, has none do so but the first; others may still,
    /// where the bit reservoir happens to be empty.
    ///
    /// The frames counted are those of audio, from the stream's start, and
    /// their samples are those they decode to, [`DELAY`] included. The
    /// frame that begins this way is the one whose start is nearest each
    /// multiple of `samples`, the later where two are as near, as
    /// `chelys-mp4` ends fragments of a duration in samples: at 44.1 kHz, a
    /// period of six seconds, 264600 samples, is mostly 230 frames, and 229
    /// every third period or so, and stays in step with the multiples. A
    /// period of `k` frames is `k` times
    /// [`samples_per_frame`](super::Encoder::samples_per_frame).
    ///
    /// The bit reservoir cannot carry bits over such a frame: what it holds
    /// is stuffing, up to 511 bytes a period (255 at the lower sampling
    /// frequencies), but for what the frame before it can spend, which is
    /// none at a variable rate where that frame is of normal blocks in
    /// MPEG-1. As no later frame can begin its main data before it, the
    /// frames before it are all given as soon as the frame before it is
    /// coded. A decoder that starts at such a frame still starts with its
    /// filterbank empty, and its first two granules or so decode unlike
    /// the whole stream's: the frame is independent of the bytes before
    /// it, not of the audio.
    ///
    /// [`DELAY`]: super::DELAY
    pub fn independent_frames_every(mut self, samples: Option<NonZeroU32>) -> Self {
        self.independent_frames_every = samples;
        self
    }

    /// Whether [`Encoder::new`] takes this configuration.
    ///
    /// # Errors
    ///
    /// As [`Encoder::new`].
    ///
    /// [`Encoder::new`]: super::Encoder::new
    pub fn check(&self) -> Result<(), ConfigError> {
        self.lower().map(|_| ())
    }

    pub(super) fn wants_info_tag(&self) -> bool {
        self.info_tag
    }

    pub(super) fn wants_mixed_blocks(&self) -> bool {
        self.mixed_blocks
    }

    pub(super) fn ancillary_bits(&self) -> usize {
        self.ancillary_bits_per_frame
    }

    pub(super) fn independent_period(&self) -> Option<NonZeroU32> {
        self.independent_frames_every
    }

    /// The stream's configuration, if every option is one the stream can
    /// have.
    pub(super) fn lower(&self) -> Result<StreamConfig, ConfigError> {
        let sample_rate = self.sample_rate;
        let fs = sampling_frequency(sample_rate)
            .ok_or(ConfigError::UnsupportedSampleRate { sample_rate })?;
        let rate = lower_rate(self.rate, fs, self.mode.channels())?;
        if self.mixed_blocks && fs == SamplingFrequency::Hz8000 {
            return Err(ConfigError::MixedBlocksUnsupported { sample_rate });
        }
        let config = StreamConfig {
            rate,
            sampling_frequency: fs,
            mode: self.mode.mode(),
            crc_protected: self.crc,
            flags: self.flags,
        };
        let max = max_ancillary_bits(&config);
        if self.ancillary_bits_per_frame > max {
            return Err(ConfigError::AncillaryTooLong {
                bits_per_frame: self.ancillary_bits_per_frame,
                max,
            });
        }
        Ok(config)
    }
}

fn lower_rate(
    rate: Rate,
    fs: SamplingFrequency,
    channels: usize,
) -> Result<rate::StreamRate, ConfigError> {
    let (sample_rate, version) = (fs.hz(), fs.version());
    let table = |kbps: u32| {
        Bitrate::from_kbps(version, kbps)
            .ok_or(ConfigError::UnsupportedBitrate { sample_rate, kbps })
    };
    let bounds = |min_kbps: Option<u32>, max_kbps: Option<u32>| {
        let mut bitrates = Bitrate::all(version);
        let lowest = match min_kbps {
            Some(kbps) => table(kbps)?,
            None => bitrates.next().expect("a table of bitrates"),
        };
        let highest = match max_kbps {
            Some(kbps) => table(kbps)?,
            None => bitrates.last().expect("a table of bitrates"),
        };
        if lowest.bits_per_second() > highest.bits_per_second() {
            return Err(ConfigError::BitrateRange {
                min_kbps: lowest.bits_per_second() / 1000,
                max_kbps: highest.bits_per_second() / 1000,
            });
        }
        Ok((lowest, highest))
    };
    Ok(match rate {
        Rate::Quality {
            level,
            min_kbps,
            max_kbps,
        } => {
            if level > crate::quality::MAX_LEVEL {
                return Err(ConfigError::QualityLevel { level });
            }
            let (lowest, highest) = bounds(min_kbps, max_kbps)?;
            let target = match fs.mpeg25() {
                true => VariableTarget::Noise {
                    noise_offset_db: calibration::noise_offset_db(level, channels),
                },
                false => {
                    let lines = f64::from(sample_rate) * channels as f64;
                    let bits_per_second =
                        (calibration::bits_per_line(level, channels, version) * lines).round();
                    VariableTarget::Budget {
                        bits_per_second: (bits_per_second as u32)
                            .clamp(lowest.bits_per_second(), highest.bits_per_second()),
                        typical_excess_db: calibration::typical_excess_db(level, channels, version),
                    }
                }
            };
            rate::StreamRate::Variable(VariableRate {
                lowest,
                highest,
                target,
            })
        }
        Rate::Constant { kbps } => rate::StreamRate::Constant(table(kbps)?),
        Rate::Mean { bits_per_second } => rate::StreamRate::Mean(
            MeanRate::new(version, bits_per_second).ok_or(ConfigError::UnsupportedMeanBitrate {
                sample_rate,
                bits_per_second,
            })?,
        ),
        Rate::Variable {
            min_kbps,
            max_kbps,
            noise_offset_db,
        } => {
            let (lowest, highest) = bounds(min_kbps, max_kbps)?;
            if !noise_offset_db.is_finite() {
                return Err(ConfigError::NoiseOffset { noise_offset_db });
            }
            rate::StreamRate::Variable(VariableRate {
                lowest,
                highest,
                target: VariableTarget::Noise { noise_offset_db },
            })
        }
        Rate::Free { bits_per_second } => rate::StreamRate::Constant(
            Bitrate::free(version, bits_per_second).ok_or_else(|| {
                let in_table = bits_per_second % 1000 == 0
                    && Bitrate::from_kbps(version, bits_per_second / 1000).is_some();
                ConfigError::UnsupportedFreeBitrate {
                    sample_rate,
                    bits_per_second,
                    in_table,
                }
            })?,
        ),
    })
}

/// Why a [`Config`] cannot be encoded.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum ConfigError {
    /// The sample rate is not one of [`SAMPLE_RATES`].
    UnsupportedSampleRate { sample_rate: u32 },
    /// A bitrate of [`Rate::Constant`], [`Rate::Quality`] or
    /// [`Rate::Variable`] is not one of
    /// the [`bitrates`] of the sample rate.
    UnsupportedBitrate { sample_rate: u32, kbps: u32 },
    /// The mean bitrate is below the lowest of the [`bitrates`] of the
    /// sample rate, or above the highest.
    UnsupportedMeanBitrate {
        sample_rate: u32,
        bits_per_second: u32,
    },
    /// The bitrate of free format is one of the [`bitrates`] (`in_table`),
    /// which free format does not code; or is not below the highest of
    /// them; or is so low that a frame cannot hold its header and side
    /// information.
    UnsupportedFreeBitrate {
        sample_rate: u32,
        bits_per_second: u32,
        in_table: bool,
    },
    /// The lowest bitrate of [`Rate::Quality`] or [`Rate::Variable`] is
    /// above its highest.
    BitrateRange { min_kbps: u32, max_kbps: u32 },
    /// The level of [`Rate::Quality`] is above
    /// [`MAX_LEVEL`](crate::quality::MAX_LEVEL).
    QualityLevel { level: u8 },
    /// The noise offset of [`Rate::Variable`] is not a finite number.
    NoiseOffset { noise_offset_db: f64 },
    /// Mixed blocks were asked for at 8 kHz, where they are not used.
    MixedBlocksUnsupported { sample_rate: u32 },
    /// More bits of ancillary data a frame were asked for than the shortest
    /// frame of the stream holds.
    AncillaryTooLong { bits_per_frame: usize, max: usize },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::UnsupportedSampleRate { sample_rate } => {
                write!(f, "unsupported sample rate: {sample_rate}")
            }
            Self::UnsupportedBitrate { sample_rate, kbps } => {
                write!(f, "unsupported bitrate at {sample_rate} Hz: {kbps} kbit/s")
            }
            Self::UnsupportedMeanBitrate {
                sample_rate,
                bits_per_second,
            } => write!(
                f,
                "unsupported mean bitrate at {sample_rate} Hz: {bits_per_second} bit/s"
            ),
            Self::UnsupportedFreeBitrate {
                sample_rate,
                bits_per_second,
                in_table: true,
            } => write!(
                f,
                "{bits_per_second} bit/s at {sample_rate} Hz is not a bitrate of free format, \
                 but one of the table"
            ),
            Self::UnsupportedFreeBitrate {
                sample_rate,
                bits_per_second,
                in_table: false,
            } => write!(
                f,
                "unsupported free format bitrate at {sample_rate} Hz: {bits_per_second} bit/s"
            ),
            Self::BitrateRange { min_kbps, max_kbps } => write!(
                f,
                "the lowest bitrate, {min_kbps} kbit/s, is above the highest, {max_kbps} kbit/s"
            ),
            Self::QualityLevel { level } => write!(
                f,
                "the level of quality is above {}: {level}",
                crate::quality::MAX_LEVEL
            ),
            Self::NoiseOffset { noise_offset_db } => {
                write!(
                    f,
                    "the noise offset is not a finite number: {noise_offset_db}"
                )
            }
            Self::MixedBlocksUnsupported { sample_rate } => {
                write!(f, "mixed blocks are not used at {sample_rate} Hz")
            }
            Self::AncillaryTooLong {
                bits_per_frame,
                max,
            } => write!(
                f,
                "{bits_per_frame} bits of ancillary data a frame exceed the {max} of the \
                 shortest frame"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}
