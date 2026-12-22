use core::time::Duration;

use nanoaudio_dsp::{Analyzer, Representation};

use crate::{OnsetStrength, math};

/// The slowest tempo that [`TempoEstimator::with_range`] accepts, in beats per minute.
const SLOWEST: f32 = 1.0;
/// The fastest tempo that [`TempoEstimator::with_range`] accepts, in beats per minute.
const FASTEST: f32 = 1000.0;
/// The largest envelope value kept, so that a sum of squares stays finite in `f32`.
const CEILING: f32 = 1e9;
/// The least ratio of the autocorrelation at half the lag to the autocorrelation at the lag, to take twice the tempo.
const DOUBLE: f32 = 0.8;

/// Estimates the tempo of music in beats per minute, from the autocorrelation of an onset strength envelope.
///
/// It feeds each frame to an [`OnsetStrength`] source and keeps the last `W` values of its envelope, smoothed over 5 hops with the weights 1, 4, 6, 4, 1. A value that is not positive, NaN included, counts as 0, and a value above 10⁹ counts as 10⁹. Once every interval, 500 ms by default, it estimates the tempo from the values of the window:
///
/// 1. It removes the mean of the window and computes the normalized autocorrelation for each lag of the range, 60 to 200 BPM by default. The normalized autocorrelation is the Pearson correlation of the window with itself delayed by the lag, from -1 to 1.
/// 2. It weights each lag with a log-normal prior, as librosa `feature.tempo` does: `exp(-0.5 * (log2(tempo / center) / deviation)²)`, with a center of 120 BPM and a deviation of 1 octave by default. It takes the lag with the largest product of the autocorrelation and the weight.
/// 3. It corrects octave errors. A pulse train of period `P` correlates as much at `2 P` as at `P`, and the prior can prefer `2 P`, half the tempo. When the autocorrelation at half the lag is at least 0.8 times the autocorrelation at the lag, it takes half the lag, twice the tempo, and checks again. It never takes twice the lag: a correlation at twice the lag is always there and tells nothing.
/// 4. It refines the lag with a parabola through the autocorrelation at the lag and its two neighbours, and converts it to beats per minute, within the range.
///
/// The confidence is the normalized autocorrelation at the chosen lag, from 0 to 1: near 1 for a steady beat, low for noise. The estimator reports no tempo when the window is flat, or when no lag of the range has a positive autocorrelation. The window is flat when the standard deviation of its values is at most the threshold, a tenth of the [`default_offset`](OnsetStrength::default_offset) of the source by default: 0.3 dB for [`EnergyStrength`](crate::EnergyStrength). The normalized autocorrelation does not depend on the scale of the values, so without the threshold, the ripple of a steady tone, a few thousandths of a dB that repeat every few hops, gives a tempo with a confidence of 1.
///
/// The smoothing makes the autocorrelation peak wider than one lag. Without it, a period between two whole hops, for example 34.48 hops at 174 BPM with a hop of 10 ms, splits its peak over two lags, and twice the period, 69 hops, looks more periodic.
///
/// It is also an [`OnsetStrength`] that passes on the values of its source, so an [`OnsetDetector`](crate::OnsetDetector) can wrap it to find onsets and the tempo from one source: `OnsetDetector::new(TempoEstimator::<_, 512>::new(source))`, then `detector.source().tempo()`.
///
/// # Window and range
///
/// The window holds `W` values, a duration of `W` hops: 5.12 s for a `W` of 512 with the 10 ms hop of [`EnergyStrength`](crate::EnergyStrength). A longer window gives a steadier estimate and follows a change of tempo more slowly. The longest period searched is half the window, so a window that is too short for the slowest tempo of the range raises it: 60 BPM with a hop of 10 ms needs a `W` of at least 200. The first estimate waits until the window holds two of the longest periods, 2 s at 60 BPM. A window of 0 or 1 value never gives a tempo.
///
/// The window needs two of the shortest periods: `W` must be at least `2 · floor(60 · sample_rate / (hop · fastest))`, 60 for 200 BPM with a hop of 10 ms. With a smaller window, the estimator never estimates and [`estimates`](Self::estimates) stays 0. A `W` of at least `2 · ceil(60 · sample_rate / (hop · slowest))` covers the whole range: 200 for 60 BPM with a hop of 10 ms.
///
/// # Accuracy
///
/// On the synthetic signals of its tests at 8 kHz, with `W` = 512 and the default settings, through [`EnergyStrength`](crate::EnergyStrength) in [`Fixed`](nanoaudio_dsp::Fixed) and [`Float`](nanoaudio_dsp::Float), it reads 70, 90, 120, 128, 150 and 174 BPM within 0.21 % from 12 s of clicks or notes, with a confidence of 0.91 or more. With every fourth beat missing, a quarter of the beats missing at random, or a weaker swung eighth note, it reads them within 0.56 %, with a confidence of 0.58 or more. A steady tone, a chord, white noise and silence give no tempo. When the tempo changes from 120 to 90 BPM, it reads 90 BPM 3 s after the change.
///
/// # Limits
///
/// A tempo outside the range reads a tempo inside it, or none. With the default range, clicks at 58 and 59 BPM read 60 BPM, with a confidence of 0.03 and 0.48, and clicks from 30 to 57 BPM give no tempo. Clicks at 201 BPM read 200 BPM, from 202 to 260 BPM half the tempo, and at 300 and 400 BPM a third of the tempo, all with a confidence of 0.89 or more. Set a range that holds the tempo of the music.
///
/// A steady tone below about 30 Hz can give a tempo. Its period is longer than a few hops, so the level of each hop of [`EnergyStrength`](crate::EnergyStrength) changes with the phase, by more than the threshold, and repeats exactly. In the tests at 8 kHz, steady sines of 5 to 29 Hz, except 25 Hz, read 120 BPM with a confidence of 1. Remove such tones before the source.
///
/// # Cost
///
/// Each hop costs a smoothing of 5 values and a store. Each estimate costs a pass over the window for the mean and one for the energy. Then, for each lag `L` of the range, it costs `n - L` steps, with `n` values in the window: two subtractions of the mean and three multiplications and additions in each step. It also costs one logarithm and one exponential for each lag, two square roots for each lag, and the octave check and the parabola: a few more lags. With `W` = 512, a hop of 10 ms and 60 to 200 BPM, the lags go from 30 to 100 hops, and an estimate costs about 95 000 multiplications and additions, twice each second by default. The whole estimate runs in the one [`analyze`](Analyzer::analyze) call that completes an interval. On a microcontroller, run the estimator outside the audio interrupt, or set a longer interval.
///
/// The estimator never allocates. It holds `W` values of `f32` and a few more fields.
///
/// ```
/// use nanoaudio_analysis::{EnergyStrength, TempoEstimator, analyze_using};
/// use nanoaudio_dsp::Float;
///
/// // A click every 0.5 s, 120 beats per minute, for 6 s.
/// let mut samples = [0.0f32; 48000];
///
/// for beat in 0..12 {
///     samples[beat * 4000..beat * 4000 + 16].fill(0.5);
/// }
///
/// let mut estimator = TempoEstimator::<_, 512>::new(EnergyStrength::new(8000));
///
/// analyze_using::<Float, _, _>(&samples, 1, &mut estimator).unwrap();
///
/// assert!((estimator.tempo().unwrap() - 120.0).abs() < 1.0);
/// assert!(estimator.confidence() > 0.9);
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TempoEstimator<S, const W: usize> {
    source: S,
    values: [f32; W],
    recent: [f32; 4],
    head: usize,
    count: u64,
    seen: u64,
    slowest: f32,
    fastest: f32,
    center: f32,
    deviation: f32,
    threshold: f32,
    interval: Duration,
    hops: u64,
    shortest: usize,
    longest: usize,
    tempo: f32,
    confidence: f32,
    estimates: u64,
}

impl<S: OnsetStrength, const W: usize> TempoEstimator<S, W> {
    /// Creates an estimator over the envelope of `source`, with the default settings.
    pub fn new(source: S) -> Self {
        let threshold = 0.1 * source.default_offset();
        let mut estimator = Self {
            source,
            values: [0.0; W],
            recent: [0.0; 4],
            head: 0,
            count: 0,
            seen: 0,
            slowest: 60.0,
            fastest: 200.0,
            center: 120.0,
            deviation: 1.0,
            threshold: 0.0,
            interval: Duration::from_millis(500),
            hops: 1,
            shortest: 0,
            longest: 0,
            tempo: 0.0,
            confidence: 0.0,
            estimates: 0,
        };

        estimator.refresh();
        estimator.with_threshold(threshold)
    }

    /// Sets the range of tempi, in beats per minute, from `slowest` to `fastest`.
    ///
    /// Both are clamped to 1 and 1000 BPM, and swapped when `slowest` is above `fastest`. A NaN gives the default, 60 or 200 BPM.
    pub fn with_range(mut self, slowest: f32, fastest: f32) -> Self {
        let clamp = |tempo: f32, default: f32| {
            if tempo.is_nan() {
                default
            } else {
                tempo.clamp(SLOWEST, FASTEST)
            }
        };
        let (slowest, fastest) = (clamp(slowest, 60.0), clamp(fastest, 200.0));

        self.slowest = slowest.min(fastest);
        self.fastest = slowest.max(fastest);
        self.refresh();
        self
    }

    /// Sets the prior: the most likely tempo `center`, in beats per minute, and the `deviation`, in octaves.
    ///
    /// The center is clamped to 1 and 1000 BPM, and the deviation to at least 0.05 octave. A NaN gives the default, 120 BPM or 1 octave. An infinite deviation weights every tempo the same.
    pub fn with_prior(mut self, center: f32, deviation: f32) -> Self {
        self.center = if center.is_nan() {
            120.0
        } else {
            center.clamp(SLOWEST, FASTEST)
        };
        self.deviation = if deviation.is_nan() {
            1.0
        } else {
            deviation.max(0.05)
        };
        self
    }

    /// Sets the threshold: the largest standard deviation of a flat window, in the unit of the values of the source. A negative or NaN threshold counts as 0.
    ///
    /// A flat window gives no tempo. With a threshold of 0, only a window of equal values is flat.
    pub fn with_threshold(mut self, threshold: f32) -> Self {
        self.threshold = threshold.max(0.0);
        self
    }

    /// Sets the time between two estimates, rounded to the nearest hop, with at least one hop.
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self.refresh();
        self
    }

    fn refresh(&mut self) {
        let rate = self.source.sample_rate().max(1) as f64;
        let hop = self.source.hop().max(1) as f64;
        let period = |tempo: f32| 60.0 * rate / (hop * tempo as f64);
        let hops = self.interval.as_secs_f64() * rate / hop + 0.5;

        self.hops = (hops as u64).max(1);
        self.shortest = (libm::floor(period(self.fastest)) as usize).max(1);
        self.longest = (libm::ceil(period(self.slowest)) as usize).min(W / 2);
    }

    /// Returns the source of the envelope.
    pub const fn source(&self) -> &S {
        &self.source
    }

    /// Returns the range of tempi, slowest first, in beats per minute.
    pub const fn range(&self) -> (f32, f32) {
        (self.slowest, self.fastest)
    }

    /// Returns the center of the prior in beats per minute and its deviation in octaves.
    pub const fn prior(&self) -> (f32, f32) {
        (self.center, self.deviation)
    }

    /// Returns the threshold of a flat window.
    pub const fn threshold(&self) -> f32 {
        self.threshold
    }

    /// Returns the number of hops between two estimates.
    pub const fn interval(&self) -> u64 {
        self.hops
    }

    /// Returns the number of estimates since creation or the last [`reset`](Self::reset).
    ///
    /// The results change only when it does, so it tells when to read them again.
    pub const fn estimates(&self) -> u64 {
        self.estimates
    }

    /// Returns the tempo of the last estimate in beats per minute, or `None` when it found none or before the first estimate.
    pub fn tempo(&self) -> Option<f32> {
        if self.tempo > 0.0 {
            Some(self.tempo)
        } else {
            None
        }
    }

    /// Returns the time between two beats of the last estimate in frames, with a fraction, or `None` when it found no tempo.
    pub fn period(&self) -> Option<f32> {
        self.tempo()
            .map(|tempo| (60.0 * self.source.sample_rate().max(1) as f64 / tempo as f64) as f32)
    }

    /// Returns how periodic the window of the last estimate was, from 0 to 1, and 0 when it found no tempo or before the first estimate.
    pub const fn confidence(&self) -> f32 {
        self.confidence
    }

    /// Forgets every frame analyzed and every estimate, keeping the settings.
    pub fn reset(&mut self) {
        self.source.reset();
        self.values = [0.0; W];
        self.recent = [0.0; 4];
        self.head = 0;
        self.count = 0;
        self.seen = 0;
        self.tempo = 0.0;
        self.confidence = 0.0;
        self.estimates = 0;
    }

    #[inline(never)]
    fn update(&mut self) {
        let strength = self.source.strength();
        let value = if strength > 0.0 {
            strength.min(CEILING)
        } else {
            0.0
        };
        let [first, second, third, fourth] = self.recent;
        let smoothed = (first + 4.0 * second + 6.0 * third + 4.0 * fourth + value) / 16.0;

        self.recent = [second, third, fourth, value];

        if W == 0 {
            return;
        }

        self.values[self.head] = smoothed;
        self.head = if self.head + 1 == W { 0 } else { self.head + 1 };
        self.count += 1;

        let available = self.count.min(W as u64) as usize;

        if self.count.is_multiple_of(self.hops)
            && self.shortest <= self.longest
            && available >= 2 * self.longest
        {
            self.estimate(available);
        }
    }

    #[inline(never)]
    fn estimate(&mut self, available: usize) {
        if available == W {
            self.values.rotate_left(self.head);
            self.head = 0;
        }

        let values = &self.values[..available];
        let (sum, squares) = values
            .iter()
            .fold((0.0f32, 0.0f32), |(sum, squares), value| {
                (sum + value, squares + value * value)
            });
        let mean = sum / available as f32;
        let energy = values
            .iter()
            .map(|value| (value - mean) * (value - mean))
            .sum::<f32>();

        self.estimates += 1;
        self.tempo = 0.0;
        self.confidence = 0.0;

        let threshold = self.threshold * self.threshold * available as f32;

        if !(energy > 1e-6 * squares && energy > threshold) {
            return;
        }

        let rate = self.source.sample_rate().max(1) as f32;
        let hop = self.source.hop().max(1) as f32;
        let tempo = |lag: f32| 60.0 * rate / (hop * lag);
        let correlation = |lag: usize| autocorrelation(values, mean, lag);
        let mut best = None;
        let mut score = 0.0f32;

        for lag in self.shortest..=self.longest {
            let distance = libm::log2f(tempo(lag as f32) / self.center) / self.deviation;
            let weighted = correlation(lag) * libm::expf(-0.5 * distance * distance);

            if weighted > score {
                best = Some(lag);
                score = weighted;
            }
        }

        let Some(mut lag) = best else {
            return;
        };
        let mut peak = correlation(lag);

        while lag / 2 >= self.shortest {
            let low = (lag / 2, correlation(lag / 2));
            let (half, value) = if lag % 2 == 0 {
                low
            } else {
                let high = (lag / 2 + 1, correlation(lag / 2 + 1));

                if low.1 >= high.1 { low } else { high }
            };

            if value < DOUBLE * peak {
                break;
            }

            lag = half;
            peak = value;
        }

        let before = correlation(lag - 1);
        let after = correlation(lag + 1);
        let curvature = before - 2.0 * peak + after;
        let offset = if curvature < 0.0 {
            (0.5 * (before - after) / curvature).clamp(-0.5, 0.5)
        } else {
            0.0
        };

        self.tempo = tempo(lag as f32 + offset).clamp(self.slowest, self.fastest);
        self.confidence = peak.clamp(0.0, 1.0);
    }
}

/// Returns the Pearson correlation of `values` less `mean` with itself delayed by `lag`, or 0 when it is not defined.
fn autocorrelation(values: &[f32], mean: f32, lag: usize) -> f32 {
    let Some(overlap) = values.len().checked_sub(lag) else {
        return 0.0;
    };
    let (early, late) = (&values[..overlap], &values[lag..]);
    let mut product = 0.0f32;
    let mut first = 0.0f32;
    let mut second = 0.0f32;

    for (early, late) in early.iter().zip(late) {
        let (early, late) = (early - mean, late - mean);

        product += early * late;
        first += early * early;
        second += late * late;
    }

    let norm = math::sqrtf(first) * math::sqrtf(second);

    if norm > 0.0 { product / norm } else { 0.0 }
}

impl<S: OnsetStrength, const W: usize> OnsetStrength for TempoEstimator<S, W> {
    fn sample_rate(&self) -> u32 {
        self.source.sample_rate()
    }

    fn hop(&self) -> u32 {
        self.source.hop()
    }

    fn hops(&self) -> u64 {
        self.source.hops()
    }

    fn strength(&self) -> f32 {
        self.source.strength()
    }

    fn position(&self, index: u64) -> u64 {
        self.source.position(index)
    }

    fn default_offset(&self) -> f32 {
        self.source.default_offset()
    }

    fn reset(&mut self) {
        TempoEstimator::reset(self);
    }
}

impl<R, S, const W: usize> Analyzer<R> for TempoEstimator<S, W>
where
    R: Representation,
    S: OnsetStrength + Analyzer<R>,
{
    #[inline]
    fn analyze(&mut self, frame: &[R::Value]) {
        self.source.analyze(frame);

        let hops = self.source.hops();

        if hops != self.seen {
            self.seen = hops;
            self.update();
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use nanoaudio_core::Sample;
    use nanoaudio_dsp::{Fixed, Float, analyze_using};

    use super::*;
    use crate::onset::testing::*;
    use crate::{EnergyStrength, OnsetDetector};

    type Estimator = TempoEstimator<EnergyStrength, 512>;

    /// The largest error of a tempo, as a fraction of the true tempo.
    const TOLERANCE: f32 = 0.01;

    fn estimator() -> Estimator {
        TempoEstimator::new(EnergyStrength::new(RATE))
    }

    /// Returns the starts of the beats at `tempo` from `start` to `end`, in frames, without the beats whose number `missing` keeps.
    fn beats(
        tempo: f32,
        start: usize,
        end: usize,
        mut missing: impl FnMut(usize) -> bool,
    ) -> Vec<usize> {
        let period = 60.0 * RATE as f32 / tempo;

        (0..)
            .map(|beat| (beat, start + (beat as f32 * period) as usize))
            .take_while(|(_, start)| *start < end)
            .filter(|(beat, _)| !missing(*beat))
            .map(|(_, start)| start)
            .collect()
    }

    /// Returns `length` frames with a click at each start.
    fn clicks(length: usize, starts: &[usize], random: &mut Random) -> Vec<f32> {
        let mut signal = std::vec![0.0f32; length + 16];

        for start in starts {
            click(&mut signal, *start, random);
        }

        signal.truncate(length);
        signal
    }

    /// Returns `length` frames with a note of 440 Hz at each start, which decays by 8.7 dB in 25 ms.
    fn pulses(length: usize, starts: &[usize]) -> Vec<f32> {
        let mut signal = std::vec![0.0f32; length + 1200];

        for start in starts {
            let mut note = [0.0f32; 1200];

            tone(&mut note, 0, 1200, 440.0, 0.5);

            for (index, value) in note.iter().enumerate() {
                signal[start + index] += value * libm::expf(-(index as f32) / 200.0);
            }
        }

        signal.truncate(length);
        signal
    }

    /// Runs `estimator` over `signal` and returns the frame, the tempo and the confidence after each estimate.
    fn estimates<R: Representation, T: Sample>(
        mut estimator: Estimator,
        signal: &[T],
    ) -> Vec<(usize, Option<f32>, f32)>
    where
        EnergyStrength: Analyzer<R>,
    {
        let mut results = Vec::new();

        for (index, block) in signal.chunks(80).enumerate() {
            let count = estimator.estimates();

            analyze_using::<R, _, _>(block, 1, &mut estimator).unwrap();

            if estimator.estimates() != count {
                results.push((
                    80 * index + block.len(),
                    estimator.tempo(),
                    estimator.confidence(),
                ));
            }
        }

        results
    }

    /// Returns the last tempo and confidence of `estimator` over `signal`, in [`Float`] and in [`Fixed`].
    fn last_with(estimator: Estimator, signal: &[f32]) -> [(Option<f32>, f32); 2] {
        let float = estimates::<Float, _>(estimator, signal);
        let fixed = estimates::<Fixed, _>(estimator, &quantize(signal));

        [float, fixed].map(|results| {
            let (_, tempo, confidence) = results.last().copied().unwrap();

            (tempo, confidence)
        })
    }

    fn last(signal: &[f32]) -> [(Option<f32>, f32); 2] {
        last_with(estimator(), signal)
    }

    /// Checks that the last tempo over `signal` is within the tolerance of `expected`, with at least `confidence`.
    fn check(signal: &[f32], expected: f32, confidence: f32) {
        for (tempo, found) in last(signal) {
            let tempo = tempo.unwrap();

            assert!(
                (tempo - expected).abs() <= TOLERANCE * expected && found >= confidence,
                "{tempo} BPM with a confidence of {found}, against {expected} BPM"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn finds_the_tempo_of_clicks_and_notes() {
        let length = 12 * RATE as usize;
        let mut random = Random(1);

        for tempo in [70.0, 90.0, 120.0, 128.0, 150.0, 174.0] {
            let starts = beats(tempo, 1000, length, |_| false);

            check(&clicks(length, &starts, &mut random), tempo, 0.85);
            check(&pulses(length, &starts), tempo, 0.85);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn finds_the_tempo_with_missing_beats_and_swing() {
        let length = 12 * RATE as usize;
        let mut random = Random(2);

        for tempo in [70.0, 90.0, 120.0, 128.0, 150.0, 174.0] {
            let period = 60.0 * RATE as f32 / tempo;
            let fourth = beats(tempo, 1000, length, |beat| beat % 4 == 3);
            let mut lost = Random(tempo as u64);
            let random_beats = beats(tempo, 1000, length, |_| lost.next().is_multiple_of(4));
            // A swung eighth note after two thirds of each beat, weaker than the beat.
            let mut swing = pulses(length, &beats(tempo, 1000, length, |_| false));
            let offbeats = beats(tempo, 1000 + (2.0 * period / 3.0) as usize, length, |_| {
                false
            });

            for (value, offbeat) in swing.iter_mut().zip(pulses(length, &offbeats)) {
                *value += 0.25 * offbeat;
            }

            check(&clicks(length, &fourth, &mut random), tempo, 0.5);
            check(&clicks(length, &random_beats, &mut random), tempo, 0.4);
            check(&swing, tempo, 0.5);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn finds_no_tempo_in_steady_sounds() {
        let length = 12 * RATE as usize;
        let mut random = Random(3);
        let mut steady = std::vec![0.0f32; length];
        let mut chord = std::vec![0.0f32; length];
        let noise: Vec<f32> = (0..length).map(|_| 0.3 * random.signed()).collect();

        tone(&mut steady, 0, length, 440.0, 0.5);
        tone(&mut chord, 0, length, 440.0, 0.3);
        tone(&mut chord, 0, length, 550.0, 0.3);

        for signal in [&steady, &chord, &std::vec![0.0; length]] {
            assert_eq!(last(signal), [(None, 0.0); 2]);
        }

        // White noise is below the default threshold. Without it, the confidence stays low.
        assert_eq!(last(&noise), [(None, 0.0); 2]);

        for (_, confidence) in last_with(estimator().with_threshold(0.0), &noise) {
            assert!(confidence < 0.2, "{confidence}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn follows_a_change_of_tempo() {
        let change = 10 * RATE as usize;
        let length = 20 * RATE as usize;
        let mut starts = beats(120.0, 1000, change, |_| false);

        starts.extend(beats(90.0, change, length, |_| false));

        let signal = clicks(length, &starts, &mut Random(4));
        let near = |tempo: Option<f32>, expected: f32| {
            tempo.is_some_and(|tempo| (tempo - expected).abs() <= TOLERANCE * expected)
        };

        for results in [
            estimates::<Float, _>(estimator(), &signal),
            estimates::<Fixed, _>(estimator(), &quantize(&signal)),
        ] {
            let (before, after): (Vec<_>, Vec<_>) =
                results.iter().partition(|(frame, _, _)| *frame <= change);
            let settled = after
                .iter()
                .rposition(|(_, tempo, _)| !near(*tempo, 90.0))
                .map_or(0, |index| index + 1);

            assert!(
                before
                    .iter()
                    .skip(2)
                    .all(|(_, tempo, _)| near(*tempo, 120.0))
            );
            // The window holds 512 hops of 10 ms: 5.12 s, or 40 960 frames.
            assert!(after[settled].0 - change <= 40960, "{:?}", after[settled]);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn finds_onsets_and_the_tempo_from_one_source() {
        let length = 8 * RATE as usize;
        let starts = beats(150.0, 1000, length - 400, |_| false);
        let signal = clicks(length, &starts, &mut Random(5));
        let mut detector = OnsetDetector::new(estimator());
        let mut onsets = 0;

        for block in signal.chunks(256) {
            analyze_using::<Float, _, _>(block, 1, &mut detector).unwrap();
            onsets += core::iter::from_fn(|| detector.next_onset()).count();
        }

        assert_eq!(onsets, starts.len());
        assert!((detector.source().tempo().unwrap() - 150.0).abs() <= 1.5);
        assert!(detector.source().source().hops() > 0);
    }

    /// A source whose values are the samples of the first channel, one for each frame, at 100 frames per second.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Envelope {
        sample_rate: u32,
        strength: f32,
        hops: u64,
    }

    impl Envelope {
        fn new(sample_rate: u32) -> Self {
            Self {
                sample_rate,
                strength: 0.0,
                hops: 0,
            }
        }
    }

    impl OnsetStrength for Envelope {
        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }

        fn hop(&self) -> u32 {
            1
        }

        fn hops(&self) -> u64 {
            self.hops
        }

        fn strength(&self) -> f32 {
            self.strength
        }

        fn position(&self, index: u64) -> u64 {
            index
        }

        fn default_offset(&self) -> f32 {
            1.0
        }

        fn reset(&mut self) {
            *self = Self::new(self.sample_rate);
        }
    }

    impl Analyzer<Float> for Envelope {
        fn analyze(&mut self, frame: &[f32]) {
            self.strength = frame.first().copied().unwrap_or(0.0);
            self.hops += 1;
        }
    }

    fn feed<const W: usize>(estimator: &mut TempoEstimator<Envelope, W>, values: &[f32]) {
        for value in values {
            Analyzer::<Float>::analyze(estimator, &[*value]);
        }
    }

    /// Returns `length` values with a pulse of 10 every `period` values.
    fn train(length: usize, period: f32) -> Vec<f32> {
        let mut values = std::vec![0.0f32; length];

        for start in (0..).map(|beat| (beat as f32 * period) as usize) {
            match values.get_mut(start) {
                Some(value) => *value = 10.0,
                None => break,
            }
        }

        values
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn corrects_octave_errors() {
        // At 100 values per second, 174 BPM is a period of 34.48 values: the pulses are 34 or 35 values apart, and always 69 values apart.
        let mut fast = TempoEstimator::<_, 256>::new(Envelope::new(100));
        // At 70 BPM, half the lag, 140 BPM, falls between two pulses.
        let mut slow = TempoEstimator::<_, 256>::new(Envelope::new(100));

        feed(&mut fast, &train(300, 6000.0 / 174.0));
        feed(&mut slow, &train(300, 6000.0 / 70.0));

        assert!((fast.tempo().unwrap() - 174.0).abs() <= 1.74);
        assert!((slow.tempo().unwrap() - 70.0).abs() <= 0.7);
        assert!(fast.confidence() > 0.8 && slow.confidence() > 0.8);

        // A narrow prior on half the tempo cannot override the check.
        let mut biased = TempoEstimator::<_, 256>::new(Envelope::new(100)).with_prior(87.0, 0.1);

        feed(&mut biased, &train(300, 6000.0 / 174.0));
        assert!((biased.tempo().unwrap() - 174.0).abs() <= 1.74);

        // An off-beat at 0.4 of the beat gives half the lag 0.67 times the autocorrelation of the lag: below the ratio of 0.8.
        let mut offbeat =
            TempoEstimator::<_, 256>::new(Envelope::new(100)).with_prior(120.0, f32::INFINITY);
        let mut values: Vec<f32> = train(300, 3000.0 / 70.0)
            .iter()
            .map(|value| 0.4 * value)
            .collect();

        for (value, beat) in values.iter_mut().zip(train(300, 6000.0 / 70.0)) {
            *value = value.max(beat);
        }

        feed(&mut offbeat, &values);
        assert!((offbeat.tempo().unwrap() - 70.0).abs() <= 0.7);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn the_prior_chooses_between_multiples() {
        // A pulse every 20 values, 300 BPM, correlates at 40, 60, 80 and 100 values: 150, 100, 75 and 60 BPM.
        for (center, expected) in [(150.0, 150.0), (100.0, 100.0)] {
            let mut estimator =
                TempoEstimator::<_, 256>::new(Envelope::new(100)).with_prior(center, 1.0);

            feed(&mut estimator, &train(300, 20.0));
            assert!((estimator.tempo().unwrap() - expected).abs() <= TOLERANCE * expected);
        }
    }

    #[test]
    fn settings() {
        let estimator = estimator();
        let ms = Duration::from_millis;

        assert_eq!(estimator.range(), (60.0, 200.0));
        assert_eq!(estimator.prior(), (120.0, 1.0));
        assert_eq!(estimator.threshold(), 0.3);
        assert_eq!(estimator.interval(), 50);
        assert_eq!((estimator.shortest, estimator.longest), (30, 100));
        assert_eq!(estimator.with_range(250.0, 50.0).range(), (50.0, 250.0));
        assert_eq!(estimator.with_range(0.0, 1e9).range(), (1.0, 1000.0));
        assert_eq!(
            estimator.with_range(f32::NAN, f32::NAN).range(),
            (60.0, 200.0)
        );
        assert_eq!(
            estimator.with_range(f32::NEG_INFINITY, 90.0).range(),
            (1.0, 90.0)
        );
        assert_eq!(
            estimator.with_prior(f32::NAN, f32::NAN).prior(),
            (120.0, 1.0)
        );
        assert_eq!(estimator.with_prior(0.0, -1.0).prior(), (1.0, 0.05));
        assert_eq!(estimator.with_threshold(f32::NAN).threshold(), 0.0);
        assert_eq!(estimator.with_threshold(-1.0).threshold(), 0.0);
        assert_eq!(estimator.with_interval(ms(0)).interval(), 1);
        assert_eq!(estimator.with_interval(ms(1234)).interval(), 123);
        assert_eq!(estimator.with_interval(Duration::MAX).interval(), u64::MAX);

        // The longest period is half the window.
        let wide = estimator.with_range(1.0, 1000.0);

        assert_eq!((wide.shortest, wide.longest), (6, 256));

        let mut empty = TempoEstimator::<_, 0>::new(EnergyStrength::new(0));
        let silence = [0i16; 2000];

        analyze_using::<Fixed, _, _>(&silence, 1, &mut empty).unwrap();
        assert_eq!((empty.tempo(), empty.estimates()), (None, 0));
        assert_eq!(empty.hops(), 2000);

        // With a hop of 10 ms, the shortest lag of 200 BPM is 30 hops: a window below 60 values never estimates.
        let mut short = TempoEstimator::<_, 59>::new(EnergyStrength::new(1000));
        let mut long = TempoEstimator::<_, 60>::new(EnergyStrength::new(1000));

        analyze_using::<Fixed, _, _>(&[0i16; 1000], 1, &mut short).unwrap();
        analyze_using::<Fixed, _, _>(&[0i16; 1000], 1, &mut long).unwrap();
        assert_eq!((short.estimates(), long.estimates()), (0, 1));
    }

    #[test]
    fn any_input_is_safe() {
        let mut random = Random(6);
        let specials = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MAX,
            f32::MIN,
            -1.0,
        ];
        let length = if cfg!(miri) { 60 } else { 4000 };
        let values: Vec<f32> = (0..length)
            .map(|_| match random.next() % 4 {
                0 => specials[(random.next() % 6) as usize],
                1 => 0.0,
                _ => 20.0 * random.signed().abs(),
            })
            .collect();
        let check = |tempo: Option<f32>, confidence: f32, range: (f32, f32)| {
            assert!(tempo.is_none_or(|tempo| (range.0..=range.1).contains(&tempo)));
            assert!((0.0..=1.0).contains(&confidence));
        };

        // At 10 values per second, the lags of 60 to 200 BPM go from 3 to 10 and fit in the large window.
        let (rates, ranges): (&[u32], &[(f32, f32)]) = if cfg!(miri) {
            (&[10], &[(60.0, 200.0), (500.0, 0.0)])
        } else {
            (
                &[0, 1, 10, 100, 8000, u32::MAX],
                &[(60.0, 200.0), (1.0, 1000.0), (120.0, 120.0), (500.0, 0.0)],
            )
        };

        for &sample_rate in rates {
            for &(slowest, fastest) in ranges {
                let mut tiny = TempoEstimator::<_, 1>::new(Envelope::new(sample_rate))
                    .with_range(slowest, fastest)
                    .with_interval(Duration::ZERO);
                let mut small = TempoEstimator::<_, 7>::new(Envelope::new(sample_rate))
                    .with_range(slowest, fastest)
                    .with_prior(f32::INFINITY, f32::INFINITY)
                    .with_interval(Duration::ZERO);
                let mut large = TempoEstimator::<_, 32>::new(Envelope::new(sample_rate))
                    .with_range(slowest, fastest)
                    .with_threshold(0.0)
                    .with_interval(Duration::from_millis(300));

                for value in &values {
                    Analyzer::<Float>::analyze(&mut tiny, &[*value]);
                    Analyzer::<Float>::analyze(&mut small, &[*value]);
                    Analyzer::<Float>::analyze(&mut large, &[*value]);
                    check(tiny.tempo(), tiny.confidence(), tiny.range());
                    check(small.tempo(), small.confidence(), small.range());
                    check(large.tempo(), large.confidence(), large.range());
                    assert!(large.period().is_none_or(|period| period > 0.0));
                }
            }
        }

        let mut flat = TempoEstimator::<_, 64>::new(Envelope::new(100)).with_threshold(0.0);

        feed(&mut flat, &[3.0; 200]);
        assert_eq!((flat.tempo(), flat.confidence()), (None, 0.0));
        assert!(flat.estimates() > 0);

        let mut steady = TempoEstimator::<_, 32>::new(Envelope::new(10));

        feed(&mut steady, &train(40, 5.0));
        assert!((steady.tempo().unwrap() - 120.0).abs() <= TOLERANCE * 120.0);
    }

    #[test]
    fn reset_forgets_the_envelope() {
        let mut estimator = TempoEstimator::<_, 256>::new(Envelope::new(100))
            .with_range(90.0, 150.0)
            .with_interval(Duration::from_secs(1));
        let fresh = estimator;

        feed(&mut estimator, &train(300, 50.0));
        assert!((estimator.tempo().unwrap() - 120.0).abs() < 0.1);
        assert!((estimator.period().unwrap() - 50.0).abs() < 0.1);

        OnsetStrength::reset(&mut estimator);
        assert_eq!(estimator, fresh);
    }
}
