use nanoaudio_dsp::{Analyzer, Fixed, Float};

use crate::{Bars, OnsetStrength, Points, Size, Spectral, Spectrum};

/// The number of bars that [`SpectralFlux`] groups the bins into.
const BARS: usize = 32;
/// The lowest and highest frequencies of the bars, in Hz, before the clamp of [`Spectrum::bars`].
const LOWEST: f32 = 50.0;
const HIGHEST: f32 = 16000.0;
const DEFAULT_FLOOR: f32 = -60.0;

/// Measures how much of the spectrum rises, an onset strength for any sound that starts, with the `fft` feature.
///
/// It transforms the signal with a [`Spectrum`] of `N` points, 256, 512 or 1024, every hop, `N / 2` frames by default. It groups the bins into 32 bars spaced logarithmically from 50 Hz to the lower of 16 kHz and half the sample rate, with [`Spectrum::bars`], so that a tone is the same part of the bars whatever `N` is. The level of a bar is the level of its loudest bin in dBFS, not lower than the floor, -60 dBFS by default. The value of a hop is the mean over the bars of the rise of the level since the hop before, in dB, or 0 for a bar that falls or stays. A steady sound, however loud, gives 0, and so does the sound that fades. A click or a noise burst that starts from silence gives the rise of every bar, and a note gives the rise of the bars of its harmonics only, about 1 to 3 bars for a pure tone. The first hop has no hop before and its value is 0.
///
/// It finds what [`EnergyStrength`](crate::EnergyStrength) misses: a new pitch at the level of the pitch before, a change of timbre, a note that starts over a chord. The window of the transform hides the exact start, so the position of a value is the middle of its window, `N / 2` frames before the end of the block. In the tests, the reported position of clicks, tone bursts and pitch changes is within `N / 2` frames of the true start.
///
/// # Default offset and measurements
///
/// The mean over the bars makes a pure tone weak: a tone that starts from silence raises 1 to 3 bars of 32. The value of a hop also varies more for a smaller `N`, because a bar groups fewer bins. [`default_offset`](OnsetStrength::default_offset) is therefore 3.0 for 256 and 512 points and 2.0 for 1024 points. It is chosen so that white noise gives almost no false onset, not to find the quietest tone. Lower it with [`OnsetDetector::with_offset`](crate::OnsetDetector::with_offset) to find more onsets, and use [`EnergyStrength`](crate::EnergyStrength) for a tone that starts from silence.
///
/// The table gives the onsets found, out of 50, for 50 tone bursts of 250 ms with a rise of 5 ms, at the peak level in dBFS, for 50 clicks of 1 ms at the amplitude of the first column, and the false onsets in 60 s of white noise. It uses the default offset and the default hop, at 16 kHz with `Float`.
///
/// | `N` | Tone -6 dBFS | -12 dBFS | -20 dBFS | -30 dBFS | Click 0.5 | 0.05 | 0.005 | Noise 0.3 | Noise 0.01 |
/// | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
/// | 256 | 28 | 14 | 7 | 1 | 50 | 23 | 0 | 76 false | 0 false |
/// | 512 | 16 | 7 | 2 | 0 | 50 | 0 | 0 | 5 false | 0 false |
/// | 1024 | 21 | 11 | 3 | 0 | 50 | 0 | 0 | 0 false | 0 false |
///
/// A found onset is one within `N / 2 + 128` frames of the true start. Each tone burst has another frequency. At the same levels, [`EnergyStrength`](crate::EnergyStrength) with its defaults found 50 of 50 bursts and 50 of 50 clicks, with no false onset in the noise.
///
/// The measurement is one run of a test program on 2026-12-21 and is not a guarantee for other signals. Other values of the offset change the result a lot: with `N` of 256 and an offset of 1.0, 50 of 50 bursts at -6 dBFS are found, with 21 false onsets in the bursts and 660 in the noise of 0.3.
///
/// # Cost
///
/// It takes the memory and the time of its [`Spectrum`], plus 32 values of `f32` for the bars, and one logarithm for each bar of each hop.
///
/// ```
/// use nanoaudio_analysis::{OnsetStrength, SpectralFlux, analyze_using};
/// use nanoaudio_dsp::Float;
///
/// let mut flux = SpectralFlux::<Float, 512>::new(8000);
/// let samples: [f32; 4096] = core::array::from_fn(|index| {
///     let frequency = if index < 2048 { 440.0 } else { 880.0 };
///
///     0.5 * (2.0 * core::f32::consts::PI * frequency * index as f32 / 8000.0).sin()
/// });
///
/// analyze_using::<Float, _, _>(&samples, 1, &mut flux).unwrap();
///
/// assert_eq!(flux.hop(), 256);
/// assert!(flux.hops() > 10);
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct SpectralFlux<R: Spectral, const N: usize>
where
    Points<N>: Size,
{
    spectrum: Spectrum<R, N>,
    bars: Bars<BARS>,
    previous: [f32; BARS],
    floor: f32,
    strength: f32,
}

impl<R: Spectral, const N: usize> SpectralFlux<R, N>
where
    Points<N>: Size,
{
    /// Creates a source for audio at `sample_rate`, with a hop of `N / 2` frames and a floor of -60 dBFS.
    pub fn new(sample_rate: u32) -> Self {
        let spectrum = Spectrum::new(sample_rate).with_hop(N as u16 / 2);

        Self {
            bars: spectrum.bars(LOWEST, HIGHEST),
            spectrum,
            previous: [0.0; BARS],
            floor: DEFAULT_FLOOR,
            strength: 0.0,
        }
    }

    /// Sets the number of frames between two values, clamped to 1 and `N`.
    ///
    /// Call it before analyzing: it forgets every frame analyzed.
    pub fn with_hop(mut self, frames: u16) -> Self {
        self.spectrum = Spectrum::new(self.spectrum.sample_rate()).with_hop(frames);
        self.reset();
        self
    }

    /// Sets the lowest level of a bar, in dBFS, clamped to -200 and +100 dBFS, and the default if `floor` is NaN.
    ///
    /// A bar that rises from below the floor counts as a rise from the floor, so that the noise of a quiet passage gives no value. Call it before analyzing: it forgets every frame analyzed.
    pub fn with_floor(mut self, floor: f32) -> Self {
        self.floor = if floor.is_nan() {
            DEFAULT_FLOOR
        } else {
            floor.clamp(-200.0, 100.0)
        };
        self.reset();
        self
    }

    /// Returns the lowest level of a bar, in dBFS.
    pub const fn floor(&self) -> f32 {
        self.floor
    }

    /// Returns the spectrum of the last hop.
    pub const fn spectrum(&self) -> &Spectrum<R, N> {
        &self.spectrum
    }

    fn rise(previous: &mut [f32; BARS], floor: f32, first: bool, decibels: [f32; BARS]) -> f32 {
        let mut sum = 0.0f32;

        for (previous, decibel) in previous.iter_mut().zip(decibels) {
            let level = decibel.max(floor);

            sum += (level - *previous).max(0.0);
            *previous = level;
        }

        if first { 0.0 } else { sum / BARS as f32 }
    }
}

impl<R: Spectral, const N: usize> OnsetStrength for SpectralFlux<R, N>
where
    Points<N>: Size,
{
    fn sample_rate(&self) -> u32 {
        self.spectrum.sample_rate()
    }

    fn hop(&self) -> u32 {
        self.spectrum.hop() as u32
    }

    fn hops(&self) -> u64 {
        self.spectrum.blocks()
    }

    fn strength(&self) -> f32 {
        self.strength
    }

    fn position(&self, index: u64) -> u64 {
        index
            .saturating_mul(self.spectrum.hop() as u64)
            .saturating_add(N as u64 / 2)
    }

    fn default_offset(&self) -> f32 {
        if N >= 1024 { 2.0 } else { 3.0 }
    }

    fn reset(&mut self) {
        self.spectrum.reset();
        self.previous = [0.0; BARS];
        self.strength = 0.0;
    }
}

impl<const N: usize> Analyzer<Fixed> for SpectralFlux<Fixed, N>
where
    Points<N>: Size,
{
    #[inline]
    fn analyze(&mut self, frame: &[i32]) {
        let blocks = self.spectrum.blocks();

        self.spectrum.analyze(frame);

        if self.spectrum.blocks() != blocks {
            let decibels = self.spectrum.bar_decibels(&self.bars);

            self.strength = Self::rise(&mut self.previous, self.floor, blocks == 0, decibels);
        }
    }
}

impl<const N: usize> Analyzer<Float> for SpectralFlux<Float, N>
where
    Points<N>: Size,
{
    #[inline]
    fn analyze(&mut self, frame: &[f32]) {
        let blocks = self.spectrum.blocks();

        self.spectrum.analyze(frame);

        if self.spectrum.blocks() != blocks {
            let decibels = self.spectrum.bar_decibels(&self.bars);

            self.strength = Self::rise(&mut self.previous, self.floor, blocks == 0, decibels);
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use nanoaudio_dsp::analyze_using;

    use super::*;
    use crate::onset::testing::*;
    use crate::{EnergyStrength, OnsetDetector};

    fn clicks<const N: usize>() -> ([f32; 16000], [usize; 6])
    where
        Points<N>: Size,
    {
        let mut random = Random(1);
        let mut signal = [0.0f32; 16000];
        let starts = [2000, 4100, 6333, 9000, 12001, 14500];

        for start in starts {
            click(&mut signal, start, &mut random);
        }

        (signal, starts)
    }

    fn detect_clicks<const N: usize>()
    where
        Points<N>: Size,
    {
        let (signal, starts) = clicks::<N>();
        let tolerance = N as u64 / 2;
        let float = detect_float(
            OnsetDetector::new(SpectralFlux::<Float, N>::new(RATE)),
            &signal,
        );
        let fixed = detect_fixed(
            OnsetDetector::new(SpectralFlux::<Fixed, N>::new(RATE)),
            &signal,
        );

        assert_positions(&float, &starts, tolerance);
        assert_positions(&fixed, &starts, tolerance);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn clicks_with_every_size() {
        detect_clicks::<256>();
        detect_clicks::<512>();
        detect_clicks::<1024>();
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn tone_bursts() {
        let mut signal = [0.0f32; 16000];
        let starts = [1600, 4001, 6400, 8800, 11205, 13600];

        for start in starts {
            tone(&mut signal, start, 1200, 440.0, 0.5);
            envelope(&mut signal[start..start + 1200], 16, 160);
        }

        let detector = || OnsetDetector::new(SpectralFlux::<Float, 256>::new(RATE));

        assert_positions(&detect_float(detector(), &signal), &starts, 128);
        assert_positions(
            &detect_fixed(
                OnsetDetector::new(SpectralFlux::<Fixed, 256>::new(RATE)),
                &signal,
            ),
            &starts,
            128,
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_new_pitch_at_the_same_level() {
        let mut signal = [0.0f32; 16000];
        let changes = [4000, 8000, 12000];

        for (index, frequency) in [440.0, 660.0, 550.0, 880.0].iter().enumerate() {
            tone(&mut signal, 4000 * index, 4000, *frequency, 0.5);
        }

        let flux = OnsetDetector::new(SpectralFlux::<Float, 256>::new(RATE));
        let energy = OnsetDetector::new(EnergyStrength::new(RATE));

        assert_positions(&detect_float(flux, &signal), &changes, 128);
        assert!(detect_float(energy, &signal).is_empty());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn steady_sounds_have_no_onset() {
        let mut random = Random(2);
        let mut signal = [[0.0f32; 16000]; 4];

        tone(&mut signal[0], 0, 16000, 440.0, 0.5);
        tone(&mut signal[0], 0, 16000, 1330.0, 0.2);
        tone(&mut signal[1], 0, 16000, 1000.0, 1.0);
        signal[3]
            .iter_mut()
            .for_each(|value| *value = 0.3 * random.signed());

        for (index, signal) in signal.iter().enumerate() {
            let detector = || {
                let detector = OnsetDetector::new(SpectralFlux::<Float, 256>::new(RATE));

                // White noise has a flux of about 2 with peaks up to 7.5 at 256 points: the default offset
                // finds a few onsets in 60 s of it, and none in one second.
                if index == 3 {
                    detector.with_offset(8.0)
                } else {
                    detector
                }
            };
            let fixed = OnsetDetector::new(SpectralFlux::<Fixed, 256>::new(RATE))
                .with_offset(detector().offset());

            assert!(detect_float(detector(), signal).is_empty(), "{index}");
            assert!(detect_fixed(fixed, signal).is_empty(), "{index}");
        }
    }

    #[test]
    fn settings() {
        let flux = SpectralFlux::<Float, 512>::new(RATE);

        assert_eq!(
            (flux.hop(), flux.floor(), flux.default_offset()),
            (256, -60.0, 3.0)
        );
        assert_eq!(SpectralFlux::<Float, 1024>::new(RATE).default_offset(), 2.0);
        assert_eq!(flux.position(3), 3 * 256 + 256);
        assert_eq!(flux.position(u64::MAX), u64::MAX);
        assert_eq!(flux.spectrum().hop(), 256);
        assert_eq!(flux.clone().with_hop(0).hop(), 1);
        assert_eq!(flux.clone().with_hop(9999).hop(), 512);
        assert_eq!(flux.clone().with_floor(f32::NAN).floor(), -60.0);
        assert_eq!(flux.clone().with_floor(-90.0).floor(), -90.0);
        assert_eq!(flux.clone().with_floor(-1000.0).floor(), -200.0);
        assert_eq!(flux.clone().with_floor(1000.0).floor(), 100.0);
        assert_eq!(flux.sample_rate(), RATE);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn reset_forgets_everything() {
        let (signal, _) = clicks::<256>();
        let mut flux = SpectralFlux::<Float, 256>::new(RATE);

        analyze_using::<Float, _, _>(&signal, 1, &mut flux).unwrap();
        assert!(flux.hops() > 0);

        flux.reset();
        assert_eq!(flux, SpectralFlux::new(RATE));
    }

    #[test]
    fn any_input_is_safe() {
        let mut random = Random(3);
        let mut float = OnsetDetector::new(SpectralFlux::<Float, 256>::new(RATE)).with_offset(0.0);
        let mut fixed = OnsetDetector::new(SpectralFlux::<Fixed, 256>::new(RATE)).with_offset(0.0);

        for _ in 0..if cfg!(miri) { 600 } else { 20000 } {
            let value = match random.next() % 8 {
                0 => f32::NAN,
                1 => f32::INFINITY,
                2 => f32::MIN,
                _ => 5.0 * random.signed(),
            };
            let integer = [i32::MIN, i32::MAX, random.next() as i32][(random.next() % 3) as usize];

            Analyzer::<Float>::analyze(&mut float, &[value, -value]);
            Analyzer::<Fixed>::analyze(&mut fixed, &[integer]);

            for strength in [float.source().strength(), fixed.source().strength()] {
                assert!((0.0..=f32::MAX).contains(&strength), "{strength}");
            }
        }

        let positions: Vec<u64> = core::iter::from_fn(|| float.next_onset())
            .map(|onset| onset.position)
            .collect();

        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
