use nanoaudio_dsp::{Analyzer, Fixed, Float};

use crate::{OnsetStrength, Points, Size, Spectral, Spectrum, math};

/// The number of bins that count, those that rise most.
const LARGEST: usize = 4;
/// The power under which a bin does not count, 30 dB below the loudest bin of the two spectra compared.
const RANGE: f32 = 0.001;
/// The largest power of a bin, +100 dBFS, so that a sum or a product stays finite.
const CEILING: f32 = 1e10;
const DEFAULT_FLOOR: f32 = -80.0;

/// Measures how much the spectrum rises, an onset strength for a new sound at any level, with the `fft` feature.
///
/// It transforms the signal with a [`Spectrum`] of `N` points, 256, 512 or 1024, every hop, `N / 2` frames by default. It compares each spectrum with the spectrum two hops before. The value of a hop is the mean of the 4 largest rises of a bin, in dB, from 0 to 30:
///
/// - Only the bins that rise most count, because a pure tone fills about 4 bins. A mean over the whole spectrum makes a tone as weak as the fluctuations of noise.
/// - A bin rises from a floor, 30 dB below the loudest bin of the two spectra, and not lower than -80 dBFS by default. Bins far below the sound do not count. Above -50 dBFS, the value does not depend on the level of the sound.
/// - A bin also rises from at least half the mean power of the bin and its two neighbours. Noise leaves some bins almost empty by chance, and the rise from such a bin is not a start.
/// - With the default hop, the windows of the two spectra do not overlap, so a quiet or slow start shows its whole rise. A comparison with one hop before gives almost no false onset from beating, but it misses more quiet notes under a sustained sound with 256 and 512 points, and more clicks with 1024 points.
///
/// The bin of 0 Hz is not used. The first hop has no hop before and its value is 0. A steady tone gives less than 0.4 from 30 Hz to 7.8 kHz at 16 kHz. Closer to 0 Hz or to half the sample rate, it can give up to about 8, which is more than the default offset. Steady white noise gives 7 to 22, with a mean of 13 to 16. The threshold of [`OnsetDetector`](crate::OnsetDetector) follows that mean, so another peak picker must do it too.
///
/// The window of the transform hides the exact start, so the position of a value is the middle of its window, `N / 2` frames before the end of the block. The reported position of clicks, of tones from silence and of pitch steps is within `N / 2` frames of the true start.
///
/// # What it finds
///
/// It finds what [`EnergyStrength`](crate::EnergyStrength) misses: a new pitch at the level of the pitch before, and a note that starts over a chord. The table gives the onsets found out of 50, as the lowest result of at least 8 runs at 16 kHz with the default settings and notes from 100 Hz to 4 kHz.
///
/// | Signal | 256 points | 512 points | 1024 points |
/// | --- | --- | --- | --- |
/// | Tone from silence, -6 to -30 dBFS | 50 | 50 | 50 |
/// | Pitch step of a fifth | 39 | 47 | 50 |
/// | Note over a chord of three tones, each as loud as the note | 32 | 40 | 41 |
/// | Click of 1 ms, amplitude 0.05 | 50 | 50 | 46 |
///
/// More points separate close pitches better, but give a coarser position. With 1024 points, quiet notes under a sustained sound, clicks and tones in noise are missed more often. At 44.1 or 48 kHz a bin is about 3 times as wide: the fifths found fall to 26, 34 and 43. Use more points there.
///
/// # What it misses
///
/// - **A quiet note under a sustained sound.** Only 30 dB below the loudest bin count. Under a steady tone, a note 15 dB lower is never found, whatever the size. A note 12 dB lower is never found with 1024 points, and a note 14 dB lower is never found with 512 points.
/// - **A pitch close to the one before, or to a tone that still sounds.** The transform does not separate sounds closer than about 2 bins. The smallest pitch step found at least 47 times of 50 from 100 Hz up at 16 kHz is an octave with 256 points, a fifth with 512 points and a fourth with 1024 points.
/// - **A very quiet click.** At an amplitude of 0.005, about half the clicks are found with 256 points, and almost none with more points.
///
/// # False onsets
///
/// - **Beating.** Two steady tones of equal level, closer than about half a bin, give repeated onsets, up to 12 each second with 256 points. There are far fewer when one tone is 3 dB weaker.
/// - **Vibrato.** With 512 or 1024 points, a vibrato of 5 Hz and half a semitone can give 1 to 3 onsets each second on some tones above about 1.7 kHz.
/// - **Noise.** With 256 points, loud white noise gives a few onsets each minute at 16 kHz, and about 5 on average at 44.1 and 48 kHz. With more points, there was at most 1. A signal that begins with noise can also give an onset in its first hops, mostly with 1024 points at 8 kHz.
/// - **The end of a tone over noise**, because the noise appears again. There is none when silence follows the tone.
///
/// A higher offset gives fewer false onsets and misses more notes.
///
/// # Cost
///
/// It takes the memory of its [`Spectrum`], plus two spectra of `N / 2 + 1` values of `f32`: 1, 2 or 4 KiB for 256, 512 or 1024 points. It also needs `N / 2 + 1` values of `f32` on the stack, after the transform has released its own.
///
/// Each hop takes the transform, two passes over the bins, at most one `f32` division for each bin, and one logarithm. [`Fixed`] does the passes in `f32` too, with a conversion from `u64` for each bin. A target with no floating-point unit, such as a Cortex-M0+, does all of this in software.
///
/// A bin above +100 dBFS counts as +100 dBFS. In [`Float`], a bin that is NaN counts as silence.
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
    /// The powers of the last two spectra. The older one is at the parity of the number of spectra before the current one.
    previous: [<Points<N> as Size>::Bins<f32>; 2],
    floor: f32,
    /// The power of the floor.
    lowest: f32,
    strength: f32,
}

impl<R: Spectral, const N: usize> SpectralFlux<R, N>
where
    Points<N>: Size,
{
    /// Creates a source for audio at `sample_rate`, with a hop of `N / 2` frames and a floor of -80 dBFS.
    pub fn new(sample_rate: u32) -> Self {
        Self {
            spectrum: Spectrum::new(sample_rate).with_hop(N as u16 / 2),
            previous: [Points::<N>::bins(0.0); 2],
            floor: DEFAULT_FLOOR,
            lowest: power(DEFAULT_FLOOR),
            strength: 0.0,
        }
    }

    /// Sets the number of frames between two values, clamped to 1 and `N`.
    ///
    /// At 16 kHz, a hop of `N / 4` with the same offset finds as many sounds as the default hop, for twice as many transforms, and a hop of `N` misses many of them. Call it before analyzing: it forgets every frame analyzed.
    pub fn with_hop(mut self, frames: u16) -> Self {
        self.spectrum = Spectrum::new(self.spectrum.sample_rate()).with_hop(frames);
        self.reset();
        self
    }

    /// Sets the lowest level of a bin, in dBFS, clamped to -200 and +100 dBFS, and the default if `floor` is NaN.
    ///
    /// A bin that rises from below the floor counts as a rise from the floor, so that the noise of a quiet passage gives no value. Call it before analyzing: it forgets every frame analyzed.
    pub fn with_floor(mut self, floor: f32) -> Self {
        self.floor = if floor.is_nan() {
            DEFAULT_FLOOR
        } else {
            floor.clamp(-200.0, 100.0)
        };
        self.lowest = power(self.floor);
        self.reset();
        self
    }

    /// Returns the lowest level of a bin, in dBFS.
    pub const fn floor(&self) -> f32 {
        self.floor
    }

    /// Returns the spectrum of the last hop.
    pub const fn spectrum(&self) -> &Spectrum<R, N> {
        &self.spectrum
    }

    /// Replaces the older of the two previous spectra by `powers`, and returns the strength between the two.
    #[inline(never)]
    fn rise(
        spectra: &mut [<Points<N> as Size>::Bins<f32>; 2],
        lowest: f32,
        blocks: u64,
        powers: impl Iterator<Item = f32>,
    ) -> f32 {
        let previous = &mut spectra[(blocks & 1) as usize];
        let mut current = Points::<N>::bins(0.0f32);
        let mut maximum = 0.0f32;

        // The bin of 0 Hz is not used: an offset of the signal is not a sound.
        for ((current, previous), power) in current
            .as_mut()
            .iter_mut()
            .zip(previous.as_ref())
            .zip(powers)
            .skip(1)
        {
            // This is false for NaN, which counts as silence.
            if power > 0.0 {
                *current = power.min(CEILING);
            }

            maximum = maximum.max(*current).max(*previous);
        }

        let floor = (maximum * RANGE).max(lowest);
        let mut largest = [1.0f32; LARGEST];

        for (bin, current) in current.as_ref().iter().enumerate().skip(1) {
            if *current <= floor {
                continue;
            }

            // Noise leaves bins that are almost empty by chance. The rise from such a bin is not a start, so a bin
            // rises from half the mean power of the bin and its two neighbours, or more.
            let before = previous.as_ref();
            let near: f32 = before[bin - 1..].iter().take(3).sum();
            let ratio = current / before[bin].max(near * (1.0 / 6.0)).max(floor);
            let place = largest.iter().take_while(|other| **other >= ratio).count();

            if place < LARGEST {
                largest[place..].rotate_right(1);
                largest[place] = ratio;
            }
        }

        *previous = current;

        if blocks == 0 {
            spectra[1] = current;

            return 0.0;
        }

        // The mean of the levels is the level of the product: it needs one logarithm. Each ratio is at most
        // `1 / RANGE`, so the product is finite.
        math::power_decibels(largest.iter().product()).max(0.0) / LARGEST as f32
    }
}

/// Returns the power of a level in dBFS.
fn power(decibels: f32) -> f32 {
    math::exp2((decibels as f64) / math::DECIBELS_PER_OCTAVE) as f32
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
        7.5
    }

    fn reset(&mut self) {
        self.spectrum.reset();
        self.previous = [Points::<N>::bins(0.0); 2];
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
            let powers = self.spectrum.powers();

            self.strength = Self::rise(&mut self.previous, self.lowest, blocks, powers);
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
            let powers = self.spectrum.powers();

            self.strength = Self::rise(&mut self.previous, self.lowest, blocks, powers);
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
    use crate::{EnergyStrength, OnsetDetector, TempoEstimator};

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

    /// Checks tones that start from silence, from 100 Hz to 3.4 kHz, and that their end gives no onset.
    fn detect_tones<const N: usize>()
    where
        Points<N>: Size,
    {
        for amplitude in [0.5, 0.1, 0.032] {
            let mut signal = std::vec![0.0f32; 12 * 4000];
            let starts: [usize; 12] = core::array::from_fn(|index| 1500 + 3957 * index);

            for (index, start) in starts.into_iter().enumerate() {
                let frequency = 100.0 * libm::powf(34.0, index as f32 / 11.0);

                tone(&mut signal, start, 2000, frequency, amplitude);
                envelope(&mut signal[start..start + 2000], 40, 40);
            }

            let tolerance = N as u64 / 2 + 64;
            let float = OnsetDetector::new(SpectralFlux::<Float, N>::new(RATE));
            let fixed = OnsetDetector::new(SpectralFlux::<Fixed, N>::new(RATE));

            assert_positions(&detect_float(float, &signal), &starts, tolerance);
            assert_positions(&detect_fixed(fixed, &signal), &starts, tolerance);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn tones_from_silence_with_every_size() {
        detect_tones::<256>();
        detect_tones::<512>();
        detect_tones::<1024>();
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_note_over_a_chord() {
        let mut signal = [0.0f32; 16000];
        let starts = [3000, 7100, 11300];

        for frequency in [262.0, 330.0, 392.0] {
            tone(&mut signal, 0, 16000, frequency, 0.1);
        }

        for (start, frequency) in starts.into_iter().zip([900.0, 1500.0, 2500.0]) {
            let mut note = [0.0f32; 2000];

            tone(&mut note, 0, 2000, frequency, 0.25);
            envelope(&mut note, 40, 40);

            for (value, note) in signal[start..].iter_mut().zip(note) {
                *value += note;
            }
        }

        let float = OnsetDetector::new(SpectralFlux::<Float, 512>::new(RATE));
        let fixed = OnsetDetector::new(SpectralFlux::<Fixed, 512>::new(RATE));

        assert_positions(&detect_float(float, &signal), &starts, 384);
        assert_positions(&detect_fixed(fixed, &signal), &starts, 384);
    }

    #[test]
    fn compares_with_the_spectrum_two_hops_before() {
        let mut signal = [0.0f32; 1536];

        // The spectrum 6 holds only the first tone, and the spectrum 8 only the second. The spectrum 7 holds both, so
        // the second tone rises by a few dB from it. Each tone is between two bins, so that it fills 4 bins.
        tone(&mut signal, 0, 1024, 515.625, 0.5);
        tone(&mut signal, 1024, 512, 1515.625, 0.5);

        let mut flux = SpectralFlux::<Float, 256>::new(RATE);

        analyze_using::<Float, _, _>(&signal[..1280], 1, &mut flux).unwrap();
        assert_eq!(flux.hops(), 9);
        assert!(flux.strength() > 20.0, "{}", flux.strength());

        analyze_using::<Float, _, _>(&signal[1280..], 1, &mut flux).unwrap();
        assert_eq!(flux.hops(), 11);
        assert!(flux.strength() < 1.0, "{}", flux.strength());
    }

    /// Checks that there is no onset from the frame `first`.
    fn detect_nothing<const N: usize>(signal: &[f32], first: usize, name: &str)
    where
        Points<N>: Size,
    {
        let float = OnsetDetector::new(SpectralFlux::<Float, N>::new(RATE));
        let fixed = OnsetDetector::new(SpectralFlux::<Fixed, N>::new(RATE));

        for mut onsets in [detect_float(float, signal), detect_fixed(fixed, signal)] {
            onsets.retain(|onset| onset.position >= first as u64);
            assert_eq!(onsets, [], "{name} {N}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn steady_sounds_have_no_onset() {
        let mut random = Random(2);
        let mut signal = [[0.0f32; 16000]; 5];

        tone(&mut signal[0], 0, 16000, 440.0, 0.5);
        tone(&mut signal[0], 0, 16000, 1330.0, 0.2);
        tone(&mut signal[1], 0, 16000, 1000.0, 1.0);
        tone(&mut signal[2], 0, 16000, 40.0, 0.5);
        signal[3]
            .iter_mut()
            .for_each(|value| *value = 0.3 * random.signed());

        for (signal, name) in signal.iter().zip(["two", "one", "low", "noise", "silence"]) {
            // The strength of noise is far from 0. The average window of the detector needs a few hops of it
            // before the threshold is above it.
            let first = |points: usize| if name == "noise" { 2 * points } else { 0 };

            detect_nothing::<256>(signal, first(256), name);
            detect_nothing::<512>(signal, first(512), name);
            detect_nothing::<1024>(signal, first(1024), name);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn fixed_and_float_agree() {
        let mut random = Random(4);
        let mut fixed = SpectralFlux::<Fixed, 256>::new(RATE);
        let mut float = SpectralFlux::<Float, 256>::new(RATE);

        for index in 0..8000u32 {
            let level = if index / 1000 % 2 == 0 { 0.02 } else { 0.4 };
            let frame: [i16; 2] =
                core::array::from_fn(|_| (level * random.signed() * 32768.0) as i16);

            Analyzer::<Fixed>::analyze(&mut fixed, &frame.map(|value| value as i32 * 65536));
            Analyzer::<Float>::analyze(&mut float, &frame.map(|value| value as f32 / 32768.0));

            let difference = fixed.strength() - float.strength();

            assert!(difference.abs() < 0.01, "{index}: {difference}");
        }

        assert_eq!(fixed.hops(), float.hops());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn an_offset_of_the_signal_is_not_a_sound() {
        let mut flux = SpectralFlux::<Float, 256>::new(RATE);
        let mut silence = SpectralFlux::<Float, 256>::new(RATE);

        for _ in 0..1000 {
            Analyzer::<Float>::analyze(&mut flux, &[0.5]);
            Analyzer::<Float>::analyze(&mut silence, &[0.0]);

            assert_eq!((flux.strength(), silence.strength()), (0.0, 0.0));
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn huge_values_give_a_finite_strength() {
        for amplitude in [1.0f32, 1e9, 1e15, 1e19, 1e30, f32::MAX] {
            let mut flux = SpectralFlux::<Float, 256>::new(RATE);
            let mut largest = 0.0f32;

            for index in 0..4000 {
                let value = if index < 1000 {
                    0.0
                } else {
                    amplitude * libm::sinf(0.7 * index as f32)
                };

                Analyzer::<Float>::analyze(&mut flux, &[value]);
                assert!((0.0..=30.01).contains(&flux.strength()), "{amplitude}");
                largest = largest.max(flux.strength());
            }

            // The transform of values above about 1e18 overflows to infinity or NaN.
            assert!(largest > 10.0 || amplitude > 1e18, "{amplitude}: {largest}");
        }
    }

    #[test]
    fn settings() {
        let flux = SpectralFlux::<Float, 512>::new(RATE);

        assert_eq!(
            (flux.hop(), flux.floor(), flux.default_offset()),
            (256, -80.0, 7.5)
        );
        assert_eq!(flux.position(3), 3 * 256 + 256);
        assert_eq!(flux.position(u64::MAX), u64::MAX);
        assert_eq!(flux.spectrum().hop(), 256);
        assert_eq!(flux.clone().with_hop(0).hop(), 1);
        assert_eq!(flux.clone().with_hop(9999).hop(), 512);
        assert_eq!(flux.clone().with_floor(f32::NAN).floor(), -80.0);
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

    #[test]
    #[cfg_attr(miri, ignore)]
    fn gives_the_tempo_of_a_melody_at_a_steady_level() {
        // Four notes of 500 ms, without silence between them: 120 BPM.
        let mut signal = std::vec![0.0f32; 12 * RATE as usize];
        let note = RATE as usize / 2;

        for (index, start) in (0..signal.len()).step_by(note).enumerate() {
            let frequency = [500.0, 1000.0, 750.0, 1500.0][index % 4];

            tone(&mut signal, start, note, frequency, 0.5);
        }

        let mut flux = TempoEstimator::<_, 512>::new(SpectralFlux::<Float, 256>::new(RATE));
        let mut energy = TempoEstimator::<_, 512>::new(EnergyStrength::new(RATE));

        analyze_using::<Float, _, _>(&signal, 1, &mut flux).unwrap();
        analyze_using::<Float, _, _>(&signal, 1, &mut energy).unwrap();

        let tempo = flux.tempo().unwrap();

        assert!((tempo / 120.0 - 1.0).abs() < 0.02, "{tempo}");
        assert_eq!(energy.tempo(), None);
    }
}
