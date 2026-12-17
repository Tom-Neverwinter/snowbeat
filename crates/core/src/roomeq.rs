//! Room / car measurement and correction, the way REW does it: an exponential sine sweep is played and recorded,
//! deconvolved into the impulse response (Farina), windowed, turned into a 1/6-octave smoothed frequency response,
//! and parametric filters are fitted to bring it to a target curve. Out comes an Equalizer APO filter file (what
//! REW exports) and a "freq dB" measurement REW can import.

use crate::dsp::{ParamFilter, ParametricEq};
use crate::sonic::fft;
use std::f32::consts::TAU;

const F1: f32 = 20.0;
const F2: f32 = 20_000.0;
const SWEEP_SECS: f32 = 5.0;
/// Below and above this the phone's own mic (uncalibrated) isn't trusted, so nothing is corrected there.
const FIT_LO: f32 = 40.0;
const FIT_HI: f32 = 12_000.0;

/// What to play: a second of silence (a sleeping Bluetooth link or a car fading in would otherwise eat the start,
/// the bass, and it's what the room sounds like without the sweep), the sweep, then a second for the room's decay.
pub fn sweep(rate: u32) -> Vec<f32> {
    let gap = vec![0.0; rate as usize];
    [gap.as_slice(), &chirp(rate), &gap].concat()
}

/// The sweep itself: 20 Hz to 20 kHz exponential, 5 s, −6 dBFS, 10 ms fades.
fn chirp(rate: u32) -> Vec<f32> {
    let n = (SWEEP_SECS * rate as f32) as usize;
    let l = SWEEP_SECS / (F2 / F1).ln();
    let fade = rate as usize / 100;
    (0..n)
        .map(|i| {
            let t = i as f32 / rate as f32;
            let g = (i.min(n - 1 - i) as f32 / fade as f32).min(1.0);
            0.5 * g * (TAU * F1 * l * ((t / l).exp() - 1.0)).sin()
        })
        .collect()
}

fn ifft(a: &mut [(f32, f32)]) {
    a.iter_mut().for_each(|c| c.1 = -c.1);
    fft(a);
    let n = a.len() as f32;
    a.iter_mut().for_each(|c| *c = (c.0 / n, -c.1 / n));
}

/// Points 1/24 octave apart from 20 Hz to 20 kHz: (Hz, dB), 0 dB = the average over 200 Hz–2 kHz.
pub type Response = Vec<(f32, f32)>;

/// The response from a recording of [`sweep`] (any delay, e.g. Bluetooth's), or why it can't be measured.
pub fn response(rec: &[f32], rate: u32) -> Result<Response, String> {
    let r = rate as usize;
    if rec.len() < r * 6 {
        return Err("The recording stopped early: try again".into());
    }
    if rec.iter().any(|x| x.abs() > 0.98) {
        return Err("Too loud for the mic: turn the volume down a little and try again".into());
    }
    // the sweep must be clearly louder than the room: the silent second before it against the middle of it (Bluetooth
    // up to half a second late). Without this a muted phone still "measures": a trace of the output leaks into the
    // mic inside the phone, and deconvolution, ~50 dB of gain, finds it.
    let rms = |x: &[f32]| (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt();
    let (room, heard) = (rms(&rec[r / 10..r * 9 / 10]), rms(&rec[r * 3 / 2..r * 11 / 2]));
    if heard < (room * 3.16).max(1e-4) {
        return Err(format!(
            "The sweep wasn't clearly louder than the room ({:.0} dB over it, 10 needed): turn the volume up, or the fan or engine off, and try again",
            20.0 * (heard / room.max(1e-9)).log10()
        ));
    }
    let s = chirp(rate);
    let n = (rec.len() + s.len()).next_power_of_two();
    let pad = |x: &[f32]| -> Vec<(f32, f32)> { x.iter().map(|&v| (v, 0.0)).chain(std::iter::repeat((0.0, 0.0))).take(n).collect() };
    let (mut sp, mut rp) = (pad(&s), pad(rec));
    fft(&mut sp);
    fft(&mut rp);
    // regularised division R/S: outside the sweep's band |S| is tiny and would only amplify noise
    let eps = 1e-3 * sp.iter().fold(0f32, |m, c| m.max(c.0 * c.0 + c.1 * c.1));
    let mut h: Vec<(f32, f32)> = sp
        .iter()
        .zip(&rp)
        .map(|(s, r)| {
            let d = s.0 * s.0 + s.1 * s.1 + eps;
            ((r.0 * s.0 + r.1 * s.1) / d, (r.1 * s.0 - r.0 * s.1) / d)
        })
        .collect();
    ifft(&mut h);
    let ir: Vec<f32> = h.iter().map(|c| c.0).collect();
    // the direct sound is the peak; the sweep's distortion lands before it (at the end, circularly), so it's cut off
    let peak = (0..n / 2).max_by(|&a, &b| ir[a].abs().total_cmp(&ir[b].abs())).unwrap_or(0);
    let noise = (ir[n / 2..n * 3 / 4].iter().map(|x| x * x).sum::<f32>() / (n / 4) as f32).sqrt();
    if ir[peak].abs() < noise * 30.0 {
        return Err("Too noisy to measure: switch the engine and fan off, keep quiet, and try again".into());
    }
    // REW-style window: 1 ms before the peak, 300 ms after (the car's or room's reflections, not its noise)
    let (pre, post) = (rate as usize / 1000, rate as usize * 3 / 10);
    let m = 65_536usize.max((pre + post).next_power_of_two());
    let bin = rate as f32 / m as f32;
    // the windowed stretch of the IR from `at`, 1/6-octave smoothed (the mean power within ±1/12 octave), in dB
    let smoothed = |at: usize| -> Vec<(f32, f32)> {
        let mut w = vec![(0.0, 0.0); m];
        for i in 0..pre + post {
            let g = if i < pre {
                0.5 - 0.5 * (std::f32::consts::PI * i as f32 / pre as f32).cos()
            } else {
                let k = (i - pre) as f32 / post as f32;
                if k < 0.8 { 1.0 } else { 0.5 + 0.5 * (std::f32::consts::PI * (k - 0.8) / 0.2).cos() }
            };
            w[i].0 = g * ir[(at + n - pre + i) % n];
        }
        fft(&mut w);
        let power: Vec<f32> = w[..m / 2].iter().map(|c| c.0 * c.0 + c.1 * c.1).collect();
        (0..)
            .map(|i| F1 * 2f32.powf(i as f32 / 24.0))
            .take_while(|&f| f <= F2)
            .map(|f| {
                let (a, b) = ((f * 2f32.powf(-1.0 / 12.0) / bin).round() as usize, (f * 2f32.powf(1.0 / 12.0) / bin).round() as usize);
                let (a, b) = (a.min(power.len() - 1), b.clamp(a + 1, power.len()));
                (f, 10.0 * (power[a..b].iter().sum::<f32>() / (b - a) as f32).max(1e-20).log10())
            })
            .collect()
    };
    // the same window over a stretch with no sound in it: the noise floor; where the speaker barely rises above it
    // (a phone's own speaker at 30 Hz, say) the "response" is only noise, so those points are left out
    let floor = smoothed(peak + n / 2);
    let mut out: Response = smoothed(peak).into_iter().zip(floor).filter(|(s, f)| s.1 > f.1 + 10.0).map(|(s, _)| s).collect();
    if out.iter().filter(|p| (200.0..=2000.0).contains(&p.0)).count() < 24 {
        return Err("Too noisy to measure: switch the engine and fan off, keep quiet, and try again".into());
    }
    let mid: Vec<f32> = out.iter().filter(|p| (200.0..=2000.0).contains(&p.0)).map(|p| p.1).collect();
    let mean = mid.iter().sum::<f32>() / mid.len() as f32;
    out.iter_mut().for_each(|p| p.1 -= mean);
    Ok(out)
}

/// The target: flat, with a few dB more bass (a "house curve", what a car or room sounds right with) and a gentle
/// treble roll-off.
pub fn target(f: f32) -> f32 {
    4.0 / (1.0 + (f / 90.0).powi(2)) - 0.5 * (f / 1000.0).log2().max(0.0)
}

/// What a peaking (RBJ cookbook) filter does at `f` Hz, in dB, at 48 kHz.
pub fn filter_db(p: &ParamFilter, f: f32) -> f32 {
    let (fs, a) = (48_000.0f32, 10f32.powf(p.gain / 40.0));
    let w0 = TAU * p.freq / fs;
    let alpha = w0.sin() / (2.0 * p.q.max(0.05));
    let c = w0.cos();
    let (b, d) = ([1.0 + alpha * a, -2.0 * c, 1.0 - alpha * a], [1.0 + alpha / a, -2.0 * c, 1.0 - alpha / a]);
    let w = TAU * f / fs;
    let mag2 = |k: [f32; 3]| {
        let re = k[0] + k[1] * w.cos() + k[2] * (2.0 * w).cos();
        let im = -k[1] * w.sin() - k[2] * (2.0 * w).sin();
        re * re + im * im
    };
    10.0 * (mag2(b) / mag2(d)).log10()
}

/// Up to 10 peaking filters that bring `resp` to [`target`] between 40 Hz and 12 kHz: peaks are cut fully (to −12
/// dB) but dips are filled only up to +6 dB, as REW does, since a deep dip is usually a cancellation no boost fixes.
pub fn fit(resp: &Response, name: &str) -> ParametricEq {
    let pts: Vec<(f32, f32)> = resp.iter().copied().filter(|p| (FIT_LO..=FIT_HI).contains(&p.0)).collect();
    let mut filters: Vec<ParamFilter> = Vec::new();
    // points given up on: a dip already boosted as far as allowed (a cancellation no boost fixes)
    let mut skip = vec![false; pts.len()];
    // where the speaker plays: out from 1 kHz until it's 12 dB down. Below and above that it can't be boosted back
    // (a phone speaker has no bass to lift), and trying only costs headroom and makes it distort; cuts are fine
    let mid = (0..pts.len()).min_by(|&a, &b| (pts[a].0 / 1000.0).log2().abs().total_cmp(&(pts[b].0 / 1000.0).log2().abs())).unwrap_or(0);
    let plays = |j: usize| pts[j].1 > -12.0;
    let low = (0..=mid).rev().take_while(|&j| plays(j)).last().unwrap_or(mid);
    let high = (mid..pts.len()).take_while(|&j| plays(j)).last().unwrap_or(mid);
    let err = |fs: &[ParamFilter]| -> Vec<f32> { pts.iter().map(|&(f, db)| db + fs.iter().map(|p| filter_db(p, f)).sum::<f32>() - target(f)).collect() };
    while filters.len() < 10 {
        let e = err(&filters);
        let score = |x: f32| if x > 0.0 { x } else { -x * 0.5 };
        let Some(i) = (0..e.len()).filter(|&j| !skip[j] && (e[j] > 0.0 || (low..=high).contains(&j))).max_by(|&a, &b| score(e[a]).total_cmp(&score(e[b]))) else { break };
        if score(e[i]) < 1.0 {
            break;
        }
        // its width: where the error falls to half, on each side
        let half = |r: &mut dyn Iterator<Item = usize>| r.take_while(|&j| e[j].signum() == e[i].signum() && e[j].abs() > e[i].abs() / 2.0).last().unwrap_or(i);
        let (lo, hi) = (half(&mut (0..=i).rev()), half(&mut (i..e.len())));
        let bw = (pts[hi].0 / pts[lo].0).log2().max(1.0 / 12.0);
        // narrow cuts only for low resonances (room/car modes); higher up a narrow wiggle moves with the mic a few
        // cm away, so only its broad shape is corrected
        let max_q = if e[i] < 0.0 { 2.0 } else if pts[i].0 < 300.0 { 8.0 } else { 3.0 };
        let q = (2f32.powf(bw / 2.0) / (2f32.powf(bw) - 1.0)).clamp(0.5, max_q);
        let gain = (-e[i]).clamp(-12.0, 6.0);
        // a dip already filled as far as allowed: leave it and go on with the rest, rather than stack boosts
        if e[i] < 0.0 && filters.iter().any(|p| p.gain > 0.0 && (p.freq / pts[i].0).log2().abs() < 0.5) {
            pts.iter().enumerate().filter(|(_, p)| (p.0 / pts[i].0).log2().abs() < 0.5).for_each(|(j, _)| skip[j] = true);
            continue;
        }
        filters.push(ParamFilter { kind: 'P', freq: pts[i].0, gain, q });
    }
    filters.sort_by(|a, b| a.freq.total_cmp(&b.freq));
    // headroom for the boosts, so the correction itself never clips
    let most = resp.iter().map(|&(f, _)| filters.iter().map(|p| filter_db(p, f)).sum::<f32>()).fold(0f32, f32::max);
    ParametricEq { name: name.to_string(), preamp: -(most * 10.0).ceil() / 10.0, filters }
}

/// Equalizer APO / REW filter text, which [`ParametricEq::parse`] reads back.
pub fn to_apo(p: &ParametricEq) -> String {
    let mut s = format!("Preamp: {:.1} dB\n", p.preamp);
    for (i, f) in p.filters.iter().enumerate() {
        s += &format!("Filter {}: ON PK Fc {:.1} Hz Gain {:.1} dB Q {:.2}\n", i + 1, f.freq, f.gain, f.q);
    }
    s
}

/// The measurement as text REW imports (File → Import frequency response).
pub fn to_rew(resp: &Response) -> String {
    let mut s = String::from("* Measured by Snowbeat\n* Freq(Hz) SPL(dB)\n");
    for (f, db) in resp {
        s += &format!("{f:.2} {db:.2}\n");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::Dsp;

    /// A phone speaker (measured on the Pixel): nothing below about 150 Hz. No boost goes there, so no headroom
    /// is spent on bass it can't play.
    #[test]
    fn a_speaker_without_bass_isnt_boosted_there() {
        let resp: Response = (0..240)
            .map(|i| {
                let f = 20.0 * 2f32.powf(i as f32 / 24.0);
                // 12 dB down at 145 Hz, 24 dB an octave below; a 4 kHz hump
                let lowcut = if f < 145.0 { -12.0 - 24.0 * (145.0 / f).log2() } else { -12.0 * (1.0 - ((f / 145.0).log2() / 1.0).min(1.0)) };
                (f, lowcut + 6.0 * (-((f / 4000.0).log2() / 0.7).powi(2)).exp())
            })
            .filter(|p| p.0 <= 20_000.0)
            .collect();
        let eq = fit(&resp, "phone");
        assert!(eq.filters.iter().all(|p| p.gain <= 0.0 || p.freq >= 140.0), "{:?}", eq.filters);
        assert!(eq.filters.iter().any(|p| p.gain < -3.0 && (p.freq / 4000.0).log2().abs() < 0.5), "the hump is still cut: {:?}", eq.filters);
        assert!(eq.preamp > -8.0, "headroom only for boosts it can play: {} {:?}", eq.preamp, eq.filters);
    }

    #[test]
    fn a_simulated_car_is_measured_and_corrected() {
        // the "car": a +9 dB boom at 70 Hz, a −6 dB hole at 2.5 kHz; 0.2 s of Bluetooth delay and a little noise
        let car = ParametricEq {
            name: "car".into(),
            preamp: -9.0,
            filters: vec![ParamFilter { kind: 'P', freq: 70.0, gain: 9.0, q: 3.0 }, ParamFilter { kind: 'P', freq: 2500.0, gain: -6.0, q: 1.5 }],
        };
        let mut d = Dsp::default();
        d.set_parametric(Some(car.clone()));
        let mut buf: Vec<f32> = vec![0.0; 9600 * 2];
        buf.extend(sweep(48_000).iter().flat_map(|&x| [x, x]));
        buf.extend(vec![0.0; 48_000 * 2 - 9600 * 2]);
        d.process(&mut buf);
        let mut seed = 1u32;
        let rec: Vec<f32> = buf
            .chunks(2)
            .map(|c| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                c[0] + 1e-4 * (seed as f32 / u32::MAX as f32 - 0.5)
            })
            .collect();
        let resp = response(&rec, 48_000).unwrap();
        let at = |f: f32| resp.iter().min_by(|a, b| (a.0 - f).abs().total_cmp(&(b.0 - f).abs())).unwrap().1;
        assert!((at(70.0) - at(500.0) - 9.0).abs() < 1.5, "boom {} vs {}", at(70.0), at(500.0));
        assert!((at(2500.0) - at(500.0) + 6.0).abs() < 1.5, "hole {}", at(2500.0));

        let p = fit(&resp, "Car");
        assert!(p.filters.len() <= 10 && p.filters.iter().all(|f| (-12.0..=6.0).contains(&f.gain)));
        let left = |f: f32| at(f) + p.filters.iter().map(|x| filter_db(x, f)).sum::<f32>() - target(f);
        for f in [60.0, 70.0, 80.0, 300.0, 1000.0, 2500.0, 5000.0] {
            assert!(left(f).abs() < 2.0, "after correction {f} Hz is off by {:.1} dB", left(f));
        }
        assert!(p.preamp <= 0.0);
        // the file round-trips through the loader REW and AutoEQ files use
        let back = ParametricEq::parse("Car", &to_apo(&p)).unwrap();
        assert_eq!(back.filters.len(), p.filters.len());
        assert!(to_rew(&resp).lines().count() > 200);

        assert!(response(&vec![0.0; 48_000 * 8], 48_000).is_err(), "silence");
        // a muted phone: only the room's noise (a fan) and a faint trace of the sweep leaking inside the phone
        let mut seed = 7u32;
        let leak: Vec<f32> = [vec![0.0; 9600], sweep(48_000), vec![0.0; 48_000 - 9600]]
            .concat()
            .iter()
            .map(|&x| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                0.02 * (seed as f32 / u32::MAX as f32 - 0.5) + 1e-4 * x
            })
            .collect();
        assert!(response(&leak, 48_000).unwrap_err().contains("louder than the room"));
        let mut clipped = rec.clone();
        clipped[1000] = 1.0;
        assert!(response(&clipped, 48_000).is_err(), "a clipping mic");
    }

    #[test]
    fn a_deep_null_does_not_stop_the_other_corrections() {
        // a −20 dB cancellation at 150 Hz, then peaks above it that must still be cut
        let pts: Response = (0..240).map(|i| F1 * 2f32.powf(i as f32 / 24.0)).map(|f| {
            let bump = |c: f32, db: f32, w: f32| db * (-((f / c).log2() / w).powi(2)).exp();
            (f, target(f) + bump(150.0, -20.0, 0.08) + bump(1200.0, 7.0, 0.3) + bump(4000.0, 6.0, 0.3))
        }).collect();
        let p = fit(&pts, "x");
        let left = |f: f32| pts.iter().min_by(|a, b| (a.0 - f).abs().total_cmp(&(b.0 - f).abs())).map(|&(f, db)| db + p.filters.iter().map(|x| filter_db(x, f)).sum::<f32>() - target(f)).unwrap();
        assert!(left(1200.0).abs() < 2.0 && left(4000.0).abs() < 2.0, "peaks left: {:.1} {:.1}", left(1200.0), left(4000.0));
        assert!(p.filters.iter().filter(|f| (f.freq / 150.0).log2().abs() < 0.5 && f.gain > 0.0).count() <= 1, "boosts stacked in the null");
    }
}
