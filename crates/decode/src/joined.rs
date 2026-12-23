//! Files put together from parts with different sample rates (`cat a.mp3 b.mp3`, radio recordings): the player has one
//! rate per file, the first part's, so the other parts are converted to it as they're decoded.

use player_encode::StereoResampler;

/// Converts blocks that aren't at the file's rate. Channels go through it in pairs, so all of them stay.
#[derive(Default)]
pub(crate) struct ToRate {
    from: u32,
    pairs: Vec<StereoResampler>,
}

impl ToRate {
    /// Whether it still holds the end of a converted part, which comes out with the next block.
    pub(crate) fn active(&self) -> bool {
        !self.pairs.is_empty()
    }

    /// `x` (interleaved, `ch` channels, always the same `ch`) from rate `from` to `to`.
    pub(crate) fn convert(&mut self, x: &[f32], ch: usize, from: u32, to: u32) -> Vec<f32> {
        let mut out = Vec::new();
        if self.active() && from != self.from {
            let ends = self.pairs.iter_mut().map(StereoResampler::finish).collect();
            join(ends, ch, &mut out);
            self.pairs.clear();
        }
        if from == to {
            out.extend_from_slice(x);
            return out;
        }
        if !self.active() {
            self.from = from;
            self.pairs = (0..ch.div_ceil(2)).map(|_| StereoResampler::new(from, to)).collect();
        }
        let parts = self.pairs.iter_mut().enumerate();
        let parts = parts.map(|(p, rs)| {
            let pair: Vec<f32> = x.chunks_exact(ch).flat_map(|f| [f[p * 2], f.get(p * 2 + 1).copied().unwrap_or(0.0)]).collect();
            rs.process(&pair)
        });
        join(parts.collect(), ch, &mut out);
        out
    }
}

/// Puts pairs of channels back together, interleaved.
fn join(pairs: Vec<Vec<f32>>, ch: usize, out: &mut Vec<f32>) {
    for i in 0..pairs.first().map_or(0, |p| p.len() / 2) {
        out.extend((0..ch).map(|c| pairs[c / 2][i * 2 + c % 2]));
    }
}

/// Every channel keeps its own sound through a change of rate and back, and the length is right.
#[test]
fn channels_and_length_survive_a_rate_change() {
    let (ch, mut c) = (3, ToRate::default());
    let block = |rate: usize| -> Vec<f32> { (0..rate).flat_map(|_| [0.1, 0.2, 0.3]).collect() };
    let mut out = Vec::new();
    for rate in [44_100u32, 22_050, 48_000, 44_100] {
        block(rate as usize).chunks(1_152 * ch).for_each(|b| out.extend(c.convert(b, ch, rate, 44_100)));
    }
    assert_eq!(out.len(), 4 * 44_100 * ch);
    for s in 0..4 {
        let f = &out[(s * 44_100 + 22_050) * ch..][..ch];
        assert!(f.iter().zip([0.1, 0.2, 0.3]).all(|(a, b)| (a - b).abs() < 1e-4), "{f:?}");
    }
}
