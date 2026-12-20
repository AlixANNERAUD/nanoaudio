use core::time::Duration;

use nanoaudio_dsp::{Analyzer, Fixed, Float};

use crate::math;

/// A source of the onset strength envelope: one value for each hop of frames, high where the sound changes.
///
/// A value is zero when the sound is steady or fades. It is positive when new energy appears. [`EnergyStrength`] is the source of this crate. `OnsetDetector` picks the peaks of the envelope. A tempo estimator can use the envelope too, for example by autocorrelation: read [`strength`](Self::strength) each time [`hops`](Self::hops) grows.
///
/// A source produces at most one value for each frame analyzed. Its values are finite and not negative.
pub trait OnsetStrength {
    /// Returns the sample rate, in Hz.
    fn sample_rate(&self) -> u32;

    /// Returns the number of frames between two values, at least 1.
    fn hop(&self) -> u32;

    /// Returns the number of values produced since creation or the last [`reset`](Self::reset).
    ///
    /// The last value changes only when it does.
    fn hops(&self) -> u64;

    /// Returns the last value, or 0 before the first.
    fn strength(&self) -> f32;

    /// Returns the frame at which the change measured by the value number `index` is assumed to start, counted from 0.
    ///
    /// It is the position that `OnsetDetector` reports for a peak at that value.
    fn position(&self, index: u64) -> u64;

    /// Returns the offset of the threshold that suits this source, in the unit of its values.
    fn default_offset(&self) -> f32;

    /// Forgets every frame analyzed, as if newly created.
    fn reset(&mut self);
}

const LEVEL_CEILING: f32 = 100.0;
const LEVEL_FLOOR: f32 = -200.0;

/// Measures how fast the level rises, an onset strength for sounds that start louder than the sound before.
///
/// It cuts the signal into blocks of one hop, 10 ms by default. The value of a block is the rise of its level in dB over the block before, or 0 when the level falls or stays. The level is the RMS of all channels in dBFS, not lower than the floor, -80 dBFS by default, so that digital silence and noise below the floor count as the same level. The first block has no block before and its value is 0. A block of the value number `k` starts at the frame `k` times the hop, which is the position of that value.
///
/// It sees only changes of level. A note that starts at the level of the note before, for example a new pitch on a steady tone, has no rise. For percussion, plucked or struck notes, and any sound that decays before the next one, this source is enough. It needs no FFT, so it suits small targets.
///
/// In [`Fixed`], each frame costs one 32-bit multiply for each channel and no floating point. A block costs one division and one logarithm in `f32`. In [`Float`], NaN counts as silence and infinity as a level of +100 dBFS.
///
/// ```
/// use nanoaudio_analysis::{EnergyStrength, OnsetStrength, analyze_using};
/// use nanoaudio_dsp::Fixed;
///
/// let mut strength = EnergyStrength::new(8000);
/// let mut samples = [0i16; 800];
/// samples[400..].fill(8000);
///
/// analyze_using::<Fixed, _, _>(&samples, 1, &mut strength).unwrap();
///
/// assert_eq!(strength.hops(), 10);
/// assert_eq!(strength.strength(), 0.0);
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EnergyStrength {
    sample_rate: u32,
    hop: u32,
    floor: f32,
    frames: u32,
    samples: u32,
    squares: u64,
    sum: f32,
    level: f32,
    strength: f32,
    hops: u64,
}

impl EnergyStrength {
    /// Creates a source for audio at `sample_rate`, with a hop of 10 ms and a floor of -80 dBFS.
    pub const fn new(sample_rate: u32) -> Self {
        let sample_rate = if sample_rate == 0 { 1 } else { sample_rate };

        Self {
            sample_rate,
            hop: hop_frames(sample_rate, 10_000),
            floor: -80.0,
            frames: 0,
            samples: 0,
            squares: 0,
            sum: 0.0,
            level: 0.0,
            strength: 0.0,
            hops: 0,
        }
    }

    /// Sets the time between two values, rounded to the nearest frame, with at least one frame.
    ///
    /// A longer hop gives a coarser position and a steadier value. Call it before analyzing: it forgets every frame analyzed.
    pub fn with_hop(mut self, hop: Duration) -> Self {
        self.hop = hop_frames(self.sample_rate, hop.as_micros());
        self.reset();
        self
    }

    /// Sets the lowest level, in dBFS, clamped to -200 and +100 dBFS, and the default if `floor` is NaN.
    ///
    /// A rise from below the floor counts as a rise from the floor, so a lower floor gives a larger value to a note that starts from silence. Call it before analyzing: it forgets every frame analyzed.
    pub fn with_floor(mut self, floor: f32) -> Self {
        self.floor = if floor.is_nan() {
            -80.0
        } else {
            floor.clamp(LEVEL_FLOOR, LEVEL_CEILING)
        };
        self.reset();
        self
    }

    /// Returns the lowest level, in dBFS.
    pub const fn floor(&self) -> f32 {
        self.floor
    }

    #[inline(always)]
    fn tick(&mut self, samples: usize) -> bool {
        self.samples = self.samples.saturating_add(samples as u32);
        self.frames += 1;
        self.frames >= self.hop
    }

    #[inline(never)]
    fn finish(&mut self, decibels: f32) {
        let level = decibels.max(self.floor).min(LEVEL_CEILING);

        self.strength = if self.hops == 0 {
            0.0
        } else {
            (level - self.level).max(0.0)
        };
        self.level = level;
        self.hops += 1;
        self.frames = 0;
        self.samples = 0;
        self.squares = 0;
        self.sum = 0.0;
    }
}

impl OnsetStrength for EnergyStrength {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn hop(&self) -> u32 {
        self.hop
    }

    fn hops(&self) -> u64 {
        self.hops
    }

    fn strength(&self) -> f32 {
        self.strength
    }

    fn position(&self, index: u64) -> u64 {
        index.saturating_mul(self.hop as u64)
    }

    fn default_offset(&self) -> f32 {
        3.0
    }

    fn reset(&mut self) {
        *self = Self {
            sample_rate: self.sample_rate,
            hop: self.hop,
            floor: self.floor,
            ..Self::new(self.sample_rate)
        };
    }
}

impl Analyzer<Fixed> for EnergyStrength {
    #[inline]
    fn analyze(&mut self, frame: &[i32]) {
        for value in frame {
            let rounded = ((value >> 15) + 1) >> 1;

            self.squares = self.squares.saturating_add((rounded * rounded) as u64);
        }

        if self.tick(frame.len()) {
            let mean = self.squares as f32 / self.samples.max(1) as f32;

            self.finish(math::DECIBELS_PER_OCTAVE_F32 * (math::log2_f32(mean) - 30.0));
        }
    }
}

impl Analyzer<Float> for EnergyStrength {
    #[inline]
    fn analyze(&mut self, frame: &[f32]) {
        self.sum += frame.iter().map(|value| value * value).sum::<f32>();

        if self.tick(frame.len()) {
            let mean = self.sum / self.samples.max(1) as f32;

            self.finish(math::power_decibels(mean));
        }
    }
}

const fn hop_frames(sample_rate: u32, microseconds: u128) -> u32 {
    let frames = (microseconds * sample_rate as u128 + 500_000) / 1_000_000;

    if frames == 0 {
        1
    } else if frames > u32::MAX as u128 {
        u32::MAX
    } else {
        frames as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 8000;

    #[test]
    fn strength_of_a_step() {
        let mut fixed = EnergyStrength::new(RATE);
        let mut float = EnergyStrength::new(RATE);
        // The rise from the floor of -80 dBFS to a level of 8000 / 32768.
        let rise = 20.0 * libm::log10f(8000.0 / 32768.0) + 80.0;

        for index in 0..800 {
            let sample = if index < 400 { 0 } else { 8000 };

            Analyzer::<Fixed>::analyze(&mut fixed, &[sample * 65536]);
            Analyzer::<Float>::analyze(&mut float, &[sample as f32 / 32768.0]);

            if index == 479 {
                assert_eq!((fixed.hops(), float.hops()), (6, 6));
                assert!((fixed.strength() - rise).abs() < 0.01);
                assert!((float.strength() - rise).abs() < 0.01);
            }
        }

        assert_eq!(
            (fixed.hops(), fixed.hop(), fixed.position(5)),
            (10, 80, 400)
        );
        assert_eq!((fixed.strength(), float.strength()), (0.0, 0.0));

        fixed.reset();
        assert_eq!(fixed, EnergyStrength::new(RATE));
    }

    #[test]
    fn settings() {
        let source = EnergyStrength::new(RATE);
        let ms = Duration::from_millis;

        assert_eq!(source.with_hop(ms(25)).hop(), 200);
        assert_eq!(source.with_hop(ms(0)).hop(), 1);
        assert_eq!(source.with_hop(Duration::MAX).hop(), u32::MAX);
        assert_eq!(EnergyStrength::new(0).sample_rate(), 1);
        assert_eq!(source.with_floor(f32::NAN).floor(), -80.0);
        assert_eq!(source.with_floor(-1e9).floor(), -200.0);
        assert_eq!(source.default_offset(), 3.0);
    }
}
