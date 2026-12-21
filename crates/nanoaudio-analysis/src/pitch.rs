use core::fmt::Debug;

use nanoaudio_dsp::{Analyzer, Fixed, Float, Representation};

use crate::{math, sealed};

/// Settings of a [`PitchDetector`], in units that do not depend on the sample rate or the frame length.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PitchSettings {
    /// Lowest fundamental frequency to detect, in Hz.
    pub minimum: f32,
    /// Highest fundamental frequency to detect, in Hz.
    pub maximum: f32,
    /// Highest normalized difference of a voiced lag, from 0 to 1.
    ///
    /// A lower threshold reports fewer blocks as voiced, and fewer octave errors on noisy or breathy sounds.
    pub threshold: f32,
}

impl PitchSettings {
    /// From 60 to 1000 Hz with a threshold of 0.15, for speech and most singing voices.
    pub const VOICE: Self = Self {
        minimum: 60.0,
        maximum: 1000.0,
        threshold: 0.15,
    };

    /// From 75 to 1400 Hz with a threshold of 0.1, for a guitar tuner: from the low E string (82.4 Hz) to the 24th fret of the high E string (1318.5 Hz).
    pub const GUITAR: Self = Self {
        minimum: 75.0,
        maximum: 1400.0,
        threshold: 0.1,
    };
}

impl Default for PitchSettings {
    fn default() -> Self {
        Self::VOICE
    }
}

/// A representation a [`PitchDetector`] can analyze, [`Fixed`] or [`Float`].
///
/// [`Fixed`] keeps the top 16 bits of each sample and computes the difference function with integer arithmetic. [`Float`] keeps an `f32` and computes it in `f32`.
pub trait Pitched: Representation + Debug + PartialEq + sealed::Sealed {
    #[doc(hidden)]
    type Stored: Copy + Debug + PartialEq;
    #[doc(hidden)]
    const ZERO: Self::Stored;

    #[doc(hidden)]
    fn store(frame: &[Self::Value], channel: Option<u8>) -> Self::Stored;

    #[doc(hidden)]
    fn difference(window: &[Self::Stored], lagged: &[Self::Stored]) -> f32;
}

// Fixed averages the channels, dividing by a power of two so that the sum of up to eight channels fits 16 bits (more channels saturate), and Float sums them. The scale does not matter: YIN normalizes each difference by the mean of the shorter ones.
impl Pitched for Fixed {
    type Stored = i16;
    const ZERO: i16 = 0;

    #[inline]
    fn store(frame: &[i32], channel: Option<u8>) -> i16 {
        match channel {
            Some(channel) => frame
                .get(channel as usize)
                .map_or(0, |value| (value >> 16) as i16),
            None => {
                let shift = math::MIX_SHIFTS[frame.len().min(8)];
                let sum = frame
                    .iter()
                    .fold(0i32, |sum, value| sum.wrapping_add(value >> 16));

                (sum >> shift).clamp(-32768, 32767) as i16
            }
        }
    }

    #[inline]
    fn difference(window: &[i16], lagged: &[i16]) -> f32 {
        let sum = window.iter().zip(lagged).fold(0u64, |sum, (left, right)| {
            let difference = (*left as i32 - *right as i32).unsigned_abs();

            sum + (difference * difference) as u64
        });

        sum as f32
    }
}

impl Pitched for Float {
    type Stored = f32;
    const ZERO: f32 = 0.0;

    #[inline]
    fn store(frame: &[f32], channel: Option<u8>) -> f32 {
        match channel {
            Some(channel) => frame.get(channel as usize).copied().unwrap_or(0.0),
            None => frame.iter().sum(),
        }
    }

    #[inline]
    fn difference(window: &[f32], lagged: &[f32]) -> f32 {
        window.iter().zip(lagged).fold(0.0, |sum, (left, right)| {
            sum + (left - right) * (left - right)
        })
    }
}

/// Estimates the fundamental frequency of a monophonic signal with YIN, for tuners and for following the pitch of a voice or an instrument.
///
/// It analyzes one selected channel or the mix of all channels, and estimates the pitch of the last `N` frames once every hop, `N / 2` frames by default. YIN (de Cheveigné and Kawahara, 2002) compares a window of the first `N / 2` frames of the block with the same window delayed by each lag up to the longest period. It normalizes each difference by its mean over the shorter lags, takes the first local minimum below the threshold, and refines it with a parabola through its neighbours. When no lag goes below the threshold, the block is unvoiced and [`frequency`](Self::frequency) returns `None`. The confidence is 1 minus the normalized difference at the chosen lag, or at the deepest lag of an unvoiced block. It is near 1 for a clean periodic sound and near 0 for noise and silence.
///
/// It follows `librosa.yin` 0.10 with `center=False` and a window of `N / 2`, except that the window starts on the first frame of the block instead of the second, that it refines the shortest lag too, and that unvoiced blocks return no frequency. From 0.11, librosa compares the whole block instead of a fixed window.
///
/// # Range and latency
///
/// The longest period fits `(N - 1) / 2` frames, rounded down, so the lowest frequency is `sample_rate / ((N - 1) / 2)`, and an estimate covers the `N` frames before it:
///
/// | `N` | Lowest at 16 kHz | Latency at 16 kHz | Lowest at 48 kHz | Latency at 48 kHz |
/// |---|---|---|---|---|
/// | 512 | 62.7 Hz | 32 ms | 188 Hz | 10.7 ms |
/// | 1024 | 31.3 Hz | 64 ms | 93.9 Hz | 21.3 ms |
/// | 2048 | 15.6 Hz | 128 ms | 46.9 Hz | 42.7 ms |
///
/// The settings narrow this range: [`lowest`](Self::lowest) and [`highest`](Self::highest) return the frequencies used. The parabola refines the shortest lag like the others, so a tone up to about one lag above the maximum still reads its frequency: up to 1050 Hz with the [voice settings](PitchSettings::VOICE) at 16 kHz. A tone further above reads the maximum or a subharmonic with a high confidence, for example 1000 Hz for 1080 Hz and 600 Hz for 1200 Hz: set the maximum above the highest note. The longest lag is not refined, so a tone at the minimum reads its period rounded to a whole frame.
///
/// # Accuracy
///
/// On the synthetic tones of its tests, with `N` = 1024, it reads within 0.2 cents of the fundamental from 65 to 330 Hz at 16 kHz, also when the fundamental is 5 to 8 times weaker than the second harmonic. The parabola errs more as the period gets shorter: 0.4 cents at 440 Hz, 2.6 cents at 880 Hz and 6 cents at 1318.5 Hz at 16 kHz, and 0.5 cents at 1000 Hz at 44.1 kHz. With white noise 14 dB below a 330 Hz tone, it reads within 11 cents. White noise alone is unvoiced, with a confidence below 0.2.
///
/// # Cost
///
/// The whole estimate runs in the one [`analyze`](Analyzer::analyze) call that completes a block, and the other calls only store a frame. On a microcontroller, run the detector outside the audio interrupt, for example in a lower-priority task that reads a buffer filled by the interrupt.
///
/// The detector holds `N` values, `i16` with [`Fixed`] and `f32` with [`Float`], and a few more fields. Each frame costs a copy, and each estimate a move of the `N - hop` values it keeps. Each estimate computes the difference for each lag from 1 to the chosen one, or to the longest period when the block is unvoiced: `N / 2` subtractions, multiplications and additions per lag, so at most `N / 2 · sample_rate / minimum`. Unvoiced blocks are the most expensive: noise and silence cost the full search. With [`Fixed`], these are 32-bit integer operations with a 64-bit sum, and only the normalization uses `f32`, a few operations per lag.
///
/// It does not compute the difference function with the `fft` feature. That would cost about `N log N` operations per estimate whatever the pitch, but it would work only with [`Float`] and `N` of 256 to 1024, need `N` complex values of stack, 8 KiB for 1024, and lose the stop at the first voiced lag, which makes high notes cheap here.
///
/// In [`Float`], a lag whose differences reach a NaN or infinite sample, and every longer lag, is never chosen.
///
/// ```
/// use nanoaudio_analysis::{PitchDetector, PitchSettings, analyze_using};
/// use nanoaudio_dsp::Float;
///
/// let tone: [f32; 2048] = core::array::from_fn(|index| {
///     0.5 * (2.0 * core::f32::consts::PI * 220.0 * index as f32 / 16000.0).sin()
/// });
/// let mut detector = PitchDetector::<Float, 1024>::with_settings(16000, PitchSettings::GUITAR);
///
/// analyze_using::<Float, _, _>(&tone, 1, &mut detector).unwrap();
///
/// let frequency = detector.frequency().unwrap();
/// assert!((frequency - 220.0).abs() < 0.5);
/// assert!(detector.confidence() > 0.9);
/// assert_eq!(detector.blocks(), 3);
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct PitchDetector<R: Pitched, const N: usize> {
    samples: [R::Stored; N],
    settings: PitchSettings,
    sample_rate: u32,
    shortest: usize,
    longest: usize,
    position: usize,
    hop: usize,
    channel: Option<u8>,
    period: f32,
    confidence: f32,
    blocks: u64,
}

impl<R: Pitched, const N: usize> PitchDetector<R, N> {
    /// The number of frames in the compared window, half the block.
    pub const WINDOW: usize = N / 2;

    /// Creates a detector with the [voice settings](PitchSettings::VOICE) for a signal at `sample_rate` Hz.
    pub fn new(sample_rate: u32) -> Self {
        Self::with_settings(sample_rate, PitchSettings::VOICE)
    }

    /// Creates a detector with `settings` for a signal at `sample_rate` Hz, at least 1, with a hop of `N / 2` frames.
    ///
    /// The shortest period is the maximum frequency's period rounded down, at least 1 frame, and the longest the minimum frequency's period rounded up, at most `(N - 1) / 2` frames. A minimum at or below 0 Hz, or NaN, gives the longest period the block allows. `N` must be at least 4.
    ///
    /// It mixes all channels until [`with_channel`](Self::with_channel) selects one.
    pub fn with_settings(sample_rate: u32, settings: PitchSettings) -> Self {
        const {
            assert!(
                N >= 4,
                "a pitch detector needs a block of at least 4 frames"
            )
        };

        let sample_rate = sample_rate.max(1);
        let rate = sample_rate as f64;
        let limit = N - Self::WINDOW - 1;
        let minimum = settings.minimum.max(0.0) as f64;
        let maximum = settings.maximum.max(0.0) as f64;
        let longest = (libm::ceil(rate / minimum) as usize).min(limit);
        let shortest = (libm::floor(rate / maximum) as usize).max(1);

        Self {
            samples: [R::ZERO; N],
            settings,
            sample_rate,
            shortest,
            longest,
            position: 0,
            hop: Self::WINDOW,
            channel: None,
            period: 0.0,
            confidence: 0.0,
            blocks: 0,
        }
    }

    /// Analyzes only the channel at `channel`, counted from 0, instead of the mix of all channels.
    ///
    /// A frame without that channel counts as silence.
    pub const fn with_channel(mut self, channel: u8) -> Self {
        self.channel = Some(channel);
        self
    }

    /// Estimates once every `frames` frames, clamped to 1 and `N`.
    ///
    /// The first estimate still waits for `N` frames.
    pub fn with_hop(mut self, frames: usize) -> Self {
        self.hop = frames.clamp(1, N);
        self
    }

    /// Returns the settings.
    pub const fn settings(&self) -> PitchSettings {
        self.settings
    }

    /// Returns the sample rate, in Hz.
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns the number of frames between two estimates.
    pub const fn hop(&self) -> usize {
        self.hop
    }

    /// Returns the lowest frequency it can report, in Hz, from the longest period.
    pub fn lowest(&self) -> f32 {
        (self.sample_rate as f64 / self.longest as f64) as f32
    }

    /// Returns the highest frequency it can report, in Hz, from the shortest period.
    ///
    /// When it is below [`lowest`](Self::lowest), the range is empty and every block is unvoiced.
    pub fn highest(&self) -> f32 {
        (self.sample_rate as f64 / self.shortest as f64) as f32
    }

    /// Returns the number of estimates completed since the start or the last [`reset`](Self::reset).
    ///
    /// The results change only when it does, so it tells when to read them again.
    pub const fn blocks(&self) -> u64 {
        self.blocks
    }

    /// Returns whether the last block was voiced.
    pub const fn is_voiced(&self) -> bool {
        self.period > 0.0
    }

    /// Returns the fundamental frequency of the last block in Hz, or `None` when it was unvoiced or before the first estimate.
    pub fn frequency(&self) -> Option<f32> {
        self.period().map(|period| self.sample_rate as f32 / period)
    }

    /// Returns the period of the last block in frames, with a fraction, or `None` when it was unvoiced or before the first estimate.
    pub fn period(&self) -> Option<f32> {
        if self.is_voiced() {
            Some(self.period)
        } else {
            None
        }
    }

    /// Returns how periodic the last block was, from 0 to 1, and 0 before the first estimate.
    pub const fn confidence(&self) -> f32 {
        self.confidence
    }

    /// Forgets every frame analyzed, as if newly created, keeping the settings, the hop and the channel.
    pub fn reset(&mut self) {
        self.samples = [R::ZERO; N];
        self.position = 0;
        self.period = 0.0;
        self.confidence = 0.0;
        self.blocks = 0;
    }

    #[inline(never)]
    fn estimate(&mut self) {
        let (window, _) = self.samples.split_at(Self::WINDOW);
        let threshold = self.settings.threshold;
        let (shortest, longest) = (self.shortest, self.longest);
        let mut sum = 0.0f32;
        let mut before = 1.0f32;
        let mut last = 1.0f32;
        let mut deepest = f32::INFINITY;
        let mut chosen = None;

        for lag in 1..=longest {
            let difference = R::difference(window, self.samples.get(lag..).unwrap_or(&[]));

            sum += difference;

            let normalized = if sum > 0.0 && sum < f32::INFINITY {
                difference * lag as f32 / sum
            } else {
                1.0
            };
            let candidate = lag - 1;
            let trough = if candidate == shortest {
                last < normalized
            } else {
                last < before && last <= normalized
            };

            if candidate >= shortest && trough && last < threshold {
                chosen = Some((candidate, before, last, normalized));
                break;
            }

            if lag >= shortest && normalized < deepest {
                deepest = normalized;
            }

            before = last;
            last = normalized;
        }

        if chosen.is_none()
            && longest >= shortest
            && (longest == shortest || last < before)
            && last < threshold
        {
            chosen = Some((longest, before, last, last));
        }

        (self.period, self.confidence) = match chosen {
            Some((lag, before, at, after)) => {
                let curvature = after + before - 2.0 * at;
                let slope = (after - before) / 2.0;
                let shift = if lag == longest || slope.abs() >= curvature.abs() {
                    0.0
                } else {
                    -slope / curvature
                };

                (lag as f32 + shift, (1.0 - at).clamp(0.0, 1.0))
            }
            None => (0.0, (1.0 - deepest).clamp(0.0, 1.0)),
        };
        self.blocks += 1;
    }
}

impl<R: Pitched, const N: usize> Analyzer<R> for PitchDetector<R, N> {
    #[inline]
    fn analyze(&mut self, frame: &[R::Value]) {
        if let Some(slot) = self.samples.get_mut(self.position) {
            *slot = R::store(frame, self.channel);
        }

        self.position += 1;

        if self.position >= N {
            self.estimate();
            self.samples.copy_within(self.hop.., 0);
            self.position = N - self.hop;
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use nanoaudio_dsp::{Stream, analyze_using, samples_using};

    use super::*;

    const REFERENCE: &str = include_str!("../tests/data/pitch.txt");
    const LENGTH: usize = 8000;

    fn length() -> usize {
        if cfg!(miri) { 1536 } else { LENGTH }
    }

    fn blocks(hop: usize) -> usize {
        (length() - 1024) / hop + 1
    }

    fn signal(rate: f64, tones: &[(f64, f64)], noise: f64) -> Vec<i16> {
        let mut state = 1u64;

        (0..length())
            .map(|index| {
                let mut value = 0.0;

                for (frequency, amplitude) in tones {
                    value += amplitude
                        * (2.0 * core::f64::consts::PI * frequency * index as f64 / rate).sin();
                }

                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                value += noise * (2.0 * ((state >> 11) as f64 / (1u64 << 53) as f64) - 1.0);

                (value * 32767.0 + 0.5).floor().clamp(-32768.0, 32767.0) as i16
            })
            .collect()
    }

    fn estimates<R: Pitched, const N: usize>(
        mut detector: PitchDetector<R, N>,
        samples: &[i16],
    ) -> Vec<(Option<f32>, f32)> {
        let mut results = Vec::new();

        for sample in samples {
            let blocks = detector.blocks();

            detector.analyze(&[R::from_sample(*sample)]);

            if detector.blocks() != blocks {
                results.push((detector.frequency(), detector.confidence()));
            }
        }

        results
    }

    fn cents(frequency: f32, expected: f64) -> f64 {
        (1200.0 * (frequency as f64 / expected).log2()).abs()
    }

    fn matches_librosa<R: Pitched>() {
        let lines = REFERENCE.lines().filter(|line| !line.starts_with('#'));

        for line in lines.filter(|line| !cfg!(miri) || line.starts_with("sine-440 ")) {
            let mut fields = line.split_whitespace();
            let name = fields.next().unwrap();
            let field = |key: &str| {
                line.split_whitespace()
                    .find_map(|field| field.strip_prefix(key)?.strip_prefix('='))
                    .unwrap()
            };
            let number = |key: &str| field(key).parse::<f64>().unwrap();
            let tones: Vec<(f64, f64)> = field("tones")
                .split(',')
                .map(|tone| {
                    let (frequency, amplitude) = tone.split_once(':').unwrap();
                    (frequency.parse().unwrap(), amplitude.parse().unwrap())
                })
                .collect();
            let expected: Vec<f64> = field("librosa")
                .split(',')
                .map(|value| value.parse().unwrap())
                .collect();
            let settings = PitchSettings {
                minimum: number("minimum") as f32,
                maximum: number("maximum") as f32,
                threshold: number("threshold") as f32,
            };
            let hop = number("hop") as usize;
            let detector = PitchDetector::<R, 1024>::with_settings(number("rate") as u32, settings)
                .with_hop(hop);
            let samples = signal(number("rate"), &tones, number("noise"));
            let results = estimates(detector, &samples);

            assert_eq!(expected.len(), (LENGTH - 1024) / hop + 1, "{name}");
            assert_eq!(results.len(), blocks(hop), "{name}");

            let tolerance = if number("noise") > 0.0 { 11.0 } else { 6.5 };

            for ((frequency, confidence), reference) in results.iter().zip(&expected) {
                let frequency = frequency.unwrap_or_else(|| panic!("{name} is unvoiced"));

                assert!(*confidence > 0.9, "{name}: {confidence}");
                assert!(cents(frequency, *reference) < 0.001, "{name}: {frequency}");
                assert!(
                    cents(frequency, tones[0].0) < tolerance,
                    "{name}: {frequency}"
                );
            }
        }
    }

    fn reports_unvoiced<R: Pitched>() {
        let silence = estimates(
            PitchDetector::<R, 1024>::new(16000),
            &[0; LENGTH][..length()],
        );

        assert_eq!(silence.len(), blocks(512));
        assert!(silence.iter().all(|result| *result == (None, 0.0)));

        let noise = signal(16000.0, &[], 0.5);
        let noise = estimates(PitchDetector::<R, 1024>::new(16000), &noise);

        assert!(noise.iter().all(|(frequency, _)| frequency.is_none()));
        assert!(noise.iter().all(|(_, confidence)| *confidence < 0.2));
    }

    fn handles_channels<R: Pitched>() {
        let tone = signal(16000.0, &[(200.0, 0.5)], 0.0);
        let stereo: Vec<i16> = tone.iter().flat_map(|sample| [0, *sample]).collect();
        let mut output = std::vec![0i16; stereo.len()];
        let mut mixed = PitchDetector::<R, 1024>::new(16000);
        let mut selected = PitchDetector::<R, 1024>::new(16000).with_channel(1);
        let mut missing = PitchDetector::<R, 1024>::new(16000).with_channel(2);

        samples_using::<R, _>(&stereo, 2)
            .unwrap()
            .tap(&mut mixed)
            .write_samples(&mut output);
        analyze_using::<R, _, _>(&stereo, 2, &mut selected).unwrap();
        analyze_using::<R, _, _>(&stereo, 2, &mut missing).unwrap();

        assert_eq!(output, stereo);

        for detector in [&mixed, &selected] {
            assert_eq!(detector.blocks(), blocks(512) as u64);
            assert!(cents(detector.frequency().unwrap(), 200.0) < 1.0);
        }

        assert_eq!(missing.frequency(), None);

        mixed.reset();

        assert_eq!(mixed.blocks(), 0);
        assert_eq!(mixed.frequency(), None);
        assert_eq!(mixed.confidence(), 0.0);
        assert_eq!(mixed.channel, None);
        assert_eq!(
            estimates(mixed.clone(), &tone),
            estimates(PitchDetector::<R, 1024>::new(16000), &tone)
        );
    }

    fn handles_edges<R: Pitched>() {
        let detector = PitchDetector::<R, 1024>::new(16000);

        assert_eq!((detector.shortest, detector.longest), (16, 267));
        assert_eq!(detector.hop(), 512);
        assert_eq!(detector.settings(), PitchSettings::default());
        assert_eq!(detector.clone().with_hop(0).hop(), 1);
        assert_eq!(detector.with_hop(5000).hop(), 1024);

        for (minimum, maximum, range) in [
            (0.0, 0.0, (usize::MAX, 511)),
            (f32::NAN, f32::NAN, (usize::MAX, 511)),
            (-5.0, f32::INFINITY, (1, 511)),
            (f32::INFINITY, -1.0, (usize::MAX, 0)),
            (1000.0, 100.0, (160, 16)),
        ] {
            let settings = PitchSettings {
                minimum,
                maximum,
                threshold: 0.1,
            };
            let detector = PitchDetector::<R, 1024>::with_settings(16000, settings);

            assert_eq!((detector.shortest, detector.longest), range);
        }

        let mut tiny = PitchDetector::<R, 4>::with_settings(0, PitchSettings::GUITAR);

        assert_eq!(tiny.sample_rate(), 1);
        assert_eq!((tiny.lowest(), tiny.highest()), (1.0, 1.0));

        for sample in [i32::MIN, i32::MAX, 0, -1, i32::MIN, i32::MAX, 0, -1] {
            tiny.analyze(&[R::from_sample(sample), R::from_sample(sample)]);
        }

        tiny.analyze(&[]);
        assert_eq!(tiny.blocks(), 3);

        let square: Vec<i32> = (0..4096)
            .map(|index| if index % 64 < 32 { i32::MAX } else { i32::MIN })
            .collect();
        let mut loud = PitchDetector::<R, 1024>::new(16000);

        analyze_using::<R, _, _>(&square, 1, &mut loud).unwrap();
        assert!(cents(loud.frequency().unwrap(), 250.0) < 1.0);
    }

    fn refines_the_edges<R: Pitched>() {
        for (frequency, read, tolerance) in [
            (980.0, 980.0, 3.0),
            (1030.0, 1030.0, 1.5),
            (1200.0, 600.0, 1.0),
        ] {
            let tone = signal(16000.0, &[(frequency, 0.5)], 0.0);

            for (read_frequency, confidence) in
                estimates(PitchDetector::<R, 1024>::new(16000), &tone)
            {
                assert!(
                    cents(read_frequency.unwrap(), read) < tolerance,
                    "{frequency}"
                );
                assert!(confidence > 0.9, "{frequency}");
            }
        }
    }

    fn follows_a_note<R: Pitched>() {
        let region = if cfg!(miri) { 1024 } else { 4096 };
        let tone = signal(16000.0, &[(250.0, 0.5)], 0.0);
        let mut detector = PitchDetector::<R, 1024>::new(16000);
        let mut voiced = 0;

        for index in 0..3 * region {
            let sample = if (region..2 * region).contains(&index) {
                tone[index % 1024]
            } else {
                0
            };
            let blocks = detector.blocks();

            detector.analyze(&[R::from_sample(sample)]);

            if detector.blocks() == blocks {
                continue;
            }

            let (start, end) = (index + 1 - 1024, index + 1);

            if start >= region && end <= 2 * region {
                let period = detector.period().unwrap();

                assert!(detector.is_voiced());
                assert!((period - 64.0).abs() < 0.01, "{period}");
                assert_eq!(detector.frequency(), Some(16000.0 / period));
                voiced += 1;
            } else if end <= region || start >= 2 * region {
                assert!(!detector.is_voiced());
                assert_eq!((detector.period(), detector.frequency()), (None, None));
                assert_eq!(detector.confidence(), 0.0);
            }
        }

        assert_eq!(voiced, (region - 1024) / 512 + 1);
    }

    #[test]
    fn fixed() {
        matches_librosa::<Fixed>();
        reports_unvoiced::<Fixed>();
        handles_channels::<Fixed>();
        handles_edges::<Fixed>();
        refines_the_edges::<Fixed>();
        follows_a_note::<Fixed>();
    }

    #[test]
    fn float() {
        matches_librosa::<Float>();
        reports_unvoiced::<Float>();
        handles_channels::<Float>();
        handles_edges::<Float>();
        refines_the_edges::<Float>();
        follows_a_note::<Float>();
    }

    #[test]
    fn float_ignores_invalid_samples() {
        // Three blocks: clean, with the invalid sample, clean again. The signal is built here
        // because `signal` is shorter under Miri.
        let tone: Vec<f32> = (0..3072)
            .map(|index| {
                (0.5 * (2.0 * core::f64::consts::PI * 300.0 * index as f64 / 16000.0).sin()) as f32
            })
            .collect();

        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut samples = tone.clone();
            samples[1024 + 100] = invalid;

            let mut detector = PitchDetector::<Float, 1024>::new(16000).with_hop(1024);
            let mut results = Vec::new();

            for sample in &samples {
                detector.analyze(&[*sample]);
                results.push((detector.frequency(), detector.confidence()));
            }

            assert_eq!(detector.blocks(), 3);
            assert!(results[1023].0.is_some() && results[2047].0.is_none());
            assert!(results[3071].0.is_some());
            assert!(
                results
                    .iter()
                    .all(|(_, confidence)| (0.0..=1.0).contains(confidence))
            );
        }
    }
}
