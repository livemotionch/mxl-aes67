//! A ring between two clocks: audio is pushed on one (the network's PTP
//! clock, or MXL's TAI clock) and pulled on the other, through a resampler.
//!
//! The two clocks differ by a few ppm. The resampling ratio (frames read per
//! frame pulled) is the rate difference PTP says (a hint, when the PTP
//! follower knows it) corrected by the ring's fill: above its target it
//! reads a little faster, below a little slower. The fill alone keeps it
//! right without a hint, only more slowly at first.
//!
//! Started from the mono send ring of the livematrix bridge; this one is
//! interleaved, `channels` per frame.

use std::collections::VecDeque;

use super::RATE;

/// Fill the ring keeps beyond the largest chunk pushed lately, in frames.
const MARGIN: usize = 96;
/// Excess above the target the ring drops at once rather than reading off.
const OVERFLOW: usize = 9_600;
/// How fast the averaged fill follows the fill, per pull: at a pull per
/// millisecond about two seconds, which smooths the sawtooth of chunked
/// pushes to a ratio ripple near 10 ppm.
const FILL_SMOOTHING: f64 = 0.0005;
/// Seconds the ratio takes to read a fill error off.
const CORRECTION_S: f64 = 10.0;
/// The most the ratio leaves 1: 1000 ppm, beyond any real clock.
const MAX_ADJUST: f64 = 1e-3;
/// Pulls per window of the chunk peak: the target follows the largest chunk
/// of the last one or two windows (10 to 20 s at a pull per millisecond),
/// so one burst does not raise the latency for good.
const PEAK_WINDOW: u32 = 10_000;

/// What one pull did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pulled {
    Audio,
    /// Still filling: silence.
    Priming,
    /// The ring ran dry part-way: the rest is silence, and it fills again.
    Underrun,
}

#[derive(Debug)]
pub struct Ring {
    channels: usize,
    /// Interleaved frames.
    samples: VecDeque<f32>,
    /// Read position in frames, relative to the front, with its fraction.
    pos: f64,
    min_target: usize,
    peak: usize,
    previous_peak: usize,
    pulls: u32,
    priming: bool,
    fill: f64,
    ratio: f64,
    hint: f64,
    pub underruns: u64,
    pub overflows: u64,
}

impl Ring {
    /// A ring of `channels` per frame that aims at no less than `min_target`
    /// frames of fill.
    pub fn new(channels: usize, min_target: usize) -> Ring {
        Ring {
            channels: channels.max(1),
            samples: VecDeque::with_capacity(OVERFLOW * 2 * channels.max(1)),
            pos: 0.0,
            min_target: min_target.max(MARGIN),
            peak: 0,
            previous_peak: 0,
            pulls: 0,
            priming: true,
            fill: 0.0,
            ratio: 1.0,
            hint: 0.0,
            underruns: 0,
            overflows: 0,
        }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The fill the ring aims at, in frames.
    pub fn target(&self) -> usize {
        (self.peak.max(self.previous_peak) + MARGIN).max(self.min_target)
    }

    /// The resampling ratio in use: frames read per frame pulled.
    pub fn ratio(&self) -> f64 {
        self.ratio
    }

    /// The pushing clock runs `hint` faster than the pulling one (2e-6:
    /// 2 ppm), as PTP measures it.
    pub fn set_hint(&mut self, hint: f64) {
        self.hint = hint.clamp(-MAX_ADJUST, MAX_ADJUST);
    }

    /// Frames ready to be read.
    pub fn available(&self) -> f64 {
        (self.samples.len() / self.channels) as f64 - self.pos
    }

    /// The averaged fill: the delay the ring adds, in frames.
    pub fn fill(&self) -> f64 {
        if self.priming {
            self.available().max(0.0)
        } else {
            self.fill
        }
    }

    /// Empty it: the next pull primes again (a new stream, a step).
    pub fn reset(&mut self) {
        self.samples.clear();
        self.pos = 0.0;
        self.priming = true;
    }

    /// Interleaved frames from the pushing side.
    pub fn push(&mut self, chunk: &[f32]) {
        let frames = chunk.len() / self.channels;
        self.peak = self.peak.max(frames);
        self.samples.extend(&chunk[..frames * self.channels]);
        let target = self.target();
        let have = self.samples.len() / self.channels;
        if have > target + OVERFLOW {
            let drop = have - target;
            self.samples.drain(..drop * self.channels);
            self.pos = 0.0;
            self.fill = target as f64;
            self.overflows += 1;
        }
    }

    /// Silence for `frames` frames: a packet that never came.
    pub fn push_silence(&mut self, frames: usize) {
        self.samples
            .extend(std::iter::repeat_n(0.0, frames * self.channels));
    }

    /// `frames` interleaved frames into `out`.
    pub fn pull(&mut self, out: &mut Vec<f32>, frames: usize) -> Pulled {
        let ch = self.channels;
        out.clear();
        out.resize(frames * ch, 0.0);
        self.pulls += 1;
        if self.pulls >= PEAK_WINDOW {
            self.pulls = 0;
            self.previous_peak = self.peak;
            self.peak = 0;
        }
        let target = self.target() as f64;
        if self.priming {
            if self.available() < target {
                return Pulled::Priming;
            }
            self.priming = false;
            self.fill = self.available();
        }
        self.fill += FILL_SMOOTHING * (self.available() - self.fill);
        let error_s = (self.fill - target) / f64::from(RATE);
        let correction = (error_s / CORRECTION_S).clamp(-MAX_ADJUST, MAX_ADJUST);
        self.ratio = (1.0 + self.hint) * (1.0 + correction);
        let have = self.samples.len() / ch;
        for f in 0..frames {
            let index = self.pos.floor() as usize;
            if index + 2 >= have {
                self.priming = true;
                self.underruns += 1;
                self.samples.clear();
                self.pos = 0.0;
                // The rest of `out` stays silent.
                return Pulled::Underrun;
            }
            let t = (self.pos - index as f64) as f32;
            let i0 = index.saturating_sub(1) * ch;
            let (i1, i2, i3) = (index * ch, (index + 1) * ch, (index + 2) * ch);
            for c in 0..ch {
                out[f * ch + c] = cubic(
                    self.samples[i0 + c],
                    self.samples[i1 + c],
                    self.samples[i2 + c],
                    self.samples[i3 + c],
                    t,
                );
            }
            self.pos += self.ratio;
        }
        // Keep one frame behind the read position for the interpolation.
        let consumed = (self.pos.floor() as usize).saturating_sub(1);
        self.samples.drain(..consumed * ch);
        self.pos -= consumed as f64;
        Pulled::Audio
    }
}

/// Catmull-Rom between `p1` and `p2`.
fn cubic(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let a = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
    let b = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
    let c = -0.5 * p0 + 0.5 * p2;
    ((a * t + b) * t + c) * t + p1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fed 20 ms chunks by a clock 100 ppm faster than the pulls, the ring
    /// settles near its target and never runs dry or overflows, both
    /// channels intact.
    fn run(hint: f64) -> Ring {
        let mut ring = Ring::new(2, 144);
        ring.set_hint(hint);
        let mut out = vec![];
        let mut produced = 0f64;
        let mut phase = 0f32;
        let mut previous = [0f32; 2];
        let mut ratios = 0f64;
        let mut audio = 0;
        for tick in 0..120_000 {
            let due = (tick as f64 + 1.0) * 48.0 * (1.0 + 100e-6);
            if due - produced >= 960.0 {
                let chunk: Vec<f32> = (0..960)
                    .flat_map(|_| {
                        phase += 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0;
                        [phase.sin() * 0.5, -phase.sin() * 0.5]
                    })
                    .collect();
                ring.push(&chunk);
                produced += 960.0;
            }
            if ring.pull(&mut out, 48) == Pulled::Audio {
                audio += 1;
                if tick >= 110_000 {
                    ratios += ring.ratio();
                }
                for f in out.chunks(2) {
                    assert!((f[0] + f[1]).abs() < 1e-6, "channels apart");
                    for c in 0..2 {
                        assert!((f[c] - previous[c]).abs() < 0.1, "click at tick {tick}");
                        previous[c] = f[c];
                    }
                }
            }
        }
        assert_eq!((ring.underruns, ring.overflows), (0, 0));
        assert!(audio > 119_000);
        let ratio = ratios / 10_000.0;
        assert!((ratio - 1.0001).abs() < 5e-6, "ratio {ratio}");
        assert!((ring.available() as usize) < ring.target() + 960 * 2);
        ring
    }

    #[test]
    fn follows_a_faster_clock_without_dropouts() {
        run(0.0);
    }

    #[test]
    fn a_right_hint_reads_the_same() {
        run(100e-6);
    }

    #[test]
    fn a_dry_ring_sends_silence_and_fills_again() {
        let mut ring = Ring::new(1, 144);
        let mut out = vec![];
        assert_eq!(ring.pull(&mut out, 48), Pulled::Priming);
        assert!(out.iter().all(|s| *s == 0.0) && out.len() == 48);
        ring.push(&[0.25; 200]);
        assert_eq!(ring.pull(&mut out, 48), Pulled::Priming);
        ring.push(&[0.25; 200]);
        assert_eq!(ring.pull(&mut out, 48), Pulled::Audio);
        assert!(out.iter().all(|s| (*s - 0.25).abs() < 1e-6));
        let mut pulls = vec![];
        for _ in 0..8 {
            pulls.push(ring.pull(&mut out, 48));
        }
        assert!(pulls.contains(&Pulled::Underrun));
        assert_eq!(ring.underruns, 1);
        assert_eq!(ring.pull(&mut out, 48), Pulled::Priming);
    }

    /// One burst raises the target for a window or two, not for good.
    #[test]
    fn a_burst_is_forgotten() {
        let mut ring = Ring::new(1, 144);
        ring.push(&vec![0.0; 2000]);
        assert_eq!(ring.target(), 2096);
        let mut out = vec![];
        for _ in 0..(2 * PEAK_WINDOW) {
            ring.push(&[0.0; 48]);
            ring.pull(&mut out, 48);
        }
        assert_eq!(ring.target(), 144);
    }
}
