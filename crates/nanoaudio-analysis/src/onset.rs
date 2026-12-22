use core::time::Duration;

use nanoaudio_dsp::{Analyzer, Fixed, Float, Representation};

use crate::math;

/// A note or a hit that starts, found by an [`OnsetDetector`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Onset {
    /// The estimated position of the start, in frames since creation or the last reset.
    ///
    /// Divide it by the sample rate to get seconds.
    pub position: u64,
    /// The onset strength at the peak, in the unit of the [`OnsetStrength`] source.
    pub strength: f32,
}

/// A source of the onset strength envelope: one value for each hop of frames, high where the sound changes.
///
/// A value is zero when the sound is steady or fades. It is positive when new energy appears. [`EnergyStrength`] and, with the `fft` feature, [`SpectralFlux`](crate::SpectralFlux) are the two sources of this crate. [`OnsetDetector`] picks the peaks of the envelope. [`TempoEstimator`](crate::TempoEstimator) estimates the tempo from the autocorrelation of the envelope. Other analyzers can read [`strength`](Self::strength) each time [`hops`](Self::hops) grows.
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

    /// Returns the frame at which the change measured by the value number `index`, counted from 0, is assumed to happen.
    ///
    /// By convention, it is the middle of the frames that the value measures. It is the position that [`OnsetDetector`] reports for a peak at that value. It does not overflow: it saturates at `u64::MAX`.
    fn position(&self, index: u64) -> u64;

    /// Returns the offset of the threshold that suits this source, in the unit of its values.
    fn default_offset(&self) -> f32;

    /// Forgets every frame analyzed, as if newly created.
    fn reset(&mut self);
}

const LEVEL_CEILING: f32 = 100.0;
const LEVEL_FLOOR: f32 = -200.0;

/// Measures how fast the level rises, an onset strength for sounds that start louder than the sound before, with no `fft` feature.
///
/// It cuts the signal into blocks of one hop, 10 ms by default. The value of a block is the rise of its level in dB over the block before, or 0 when the level falls or stays. The level is the RMS of all channels in dBFS, not lower than the floor, -80 dBFS by default, so that digital silence and noise below the floor count as the same level. The first block has no block before and its value is 0. The block of the value number `k` covers one hop of frames from `k` times the hop, and the position of that value is the middle of the block, `k` times the hop plus half a hop. On clicks, tone bursts and plucked notes with silence or a quiet decay before them, the reported position is within half a hop of the true start. When a sound starts over a background, the largest rise can come in the block after the start. A tone of amplitude 0.1 over uniform noise of amplitude 0.05, about 8 dB louder than the noise, gave an error of 60 frames at 8 kHz and 80 frames per hop, 0.75 hop after the start. A sound quieter than its background raises the level by less than the default offset, so it is mostly missed.
///
/// It sees only changes of level. A note that starts at the level of the note before, for example a new pitch on a steady tone, has no rise. Use [`SpectralFlux`](crate::SpectralFlux) for those, at the cost of an FFT for each hop. For percussion, plucked or struck notes, and any sound that decays before the next one, this source is enough. It is the one for targets with no room for an FFT.
///
/// In [`Fixed`], each frame costs one 32-bit multiply for each channel and no floating point. It rounds each sample to 16 bits first, so a level below about -96 dBFS reads as digital silence, whatever the floor. A block costs one division and one logarithm in `f32`. In [`Float`], NaN counts as silence and infinity as a level of +100 dBFS.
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
    /// A rise from below the floor counts as a rise from the floor, so a lower floor gives a larger value to a note that starts from silence. [`Fixed`] cannot see a level below about -96 dBFS, so a floor lower than that changes only [`Float`]. Call it before analyzing: it forgets every frame analyzed.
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
        index
            .saturating_mul(self.hop as u64)
            .saturating_add(self.hop as u64 / 2)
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

/// The number of values the peak picking remembers.
const HISTORY: usize = 32;
/// The longest window of the peak picking on either side of a value, in hops.
const LIMIT: u8 = 15;
/// The number of onsets kept until [`OnsetDetector::next_onset`] reads them.
const QUEUE: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Peaks {
    values: [f32; HISTORY],
    count: u64,
    last: Option<u64>,
    before_maximum: u8,
    after_maximum: u8,
    before_average: u8,
    after_average: u8,
    distance: u32,
    offset: f32,
}

impl Peaks {
    const fn new(offset: f32) -> Self {
        Self {
            values: [0.0; HISTORY],
            count: 0,
            last: None,
            before_maximum: 0,
            after_maximum: 0,
            before_average: 0,
            after_average: 0,
            distance: 1,
            offset,
        }
    }

    fn at(&self, index: u64) -> f32 {
        self.values[index as usize & (HISTORY - 1)]
    }

    fn window(&self, candidate: u64, before: u8, after: u8) -> impl Iterator<Item = f32> + '_ {
        (candidate.saturating_sub(before as u64)..=candidate + after as u64)
            .map(|index| self.at(index))
    }

    /// Adds a value and returns the peak that it confirms, if any, as its index and value.
    ///
    /// The peak is the value `max(after_maximum, after_average)` hops before the newest one, so that its whole window is known.
    fn push(&mut self, value: f32) -> Option<(u64, f32)> {
        let value = if value > 0.0 {
            value.min(f32::MAX)
        } else {
            0.0
        };

        self.values[self.count as usize & (HISTORY - 1)] = value;
        self.count += 1;

        let after = self.after_maximum.max(self.after_average) as u64;
        let candidate = (self.count - 1).checked_sub(after)?;
        let peak = self.at(candidate);

        if peak <= 0.0
            || !self
                .window(candidate, self.before_maximum, self.after_maximum)
                .all(|other| peak >= other)
        {
            return None;
        }

        let (sum, count) = self
            .window(candidate, self.before_average, self.after_average)
            .fold((0.0f32, 0u32), |(sum, count), other| {
                (sum + other, count + 1)
            });

        if peak < sum / count as f32 + self.offset {
            return None;
        }

        if self
            .last
            .is_some_and(|last| candidate - last < self.distance as u64)
        {
            return None;
        }

        self.last = Some(candidate);

        Some((candidate, peak))
    }
}

/// Tells when a note or a hit starts, by picking the peaks of an onset strength envelope.
///
/// It feeds each frame to an [`OnsetStrength`] source, which produces one value for each hop, and picks the peaks of those values as [`Onset`]s. A value is a peak when:
///
/// - it is the largest value of the maximum window, around it;
/// - it is at least the mean of the values of the average window, around it, plus the offset, so that the threshold follows the level of the envelope;
/// - it is at least the minimum distance after the last onset, which keeps the first of two close peaks.
///
/// This is the peak picking rule of librosa `util.peak_pick`, which `onset_detect` calls: a local maximum, at least the local mean plus an offset, a minimum distance after the last peak, windows cut at the start of the signal. Each window here reaches from `before` hops before the peak to `after` hops after it. The defaults differ, because this detector works on a stream, with no scaling of the whole envelope. librosa scales the envelope to 0 to 1 and uses an offset of 0.07, a maximum window of 30 ms before and no frame after, an average window of 100 ms before and 100 ms after, and a wait of 30 ms. Here the offset is in the unit of the source, the two windows reach 30 ms after the peak, so that the latency is 30 ms and not 100 ms, and the minimum distance is 50 ms. A peak needs the values after it, so an onset is reported [`latency`](Self::latency) frames after the peak, plus the delay of the source, which is half its window for a spectral source. Positions are counted in frames since creation or the last [`reset`](Self::reset).
///
/// | Setting | Default | Method |
/// |---|---|---|
/// | Maximum window | 30 ms before, 30 ms after | [`with_maximum_window`](Self::with_maximum_window) |
/// | Average window | 100 ms before, 30 ms after | [`with_average_window`](Self::with_average_window) |
/// | Offset | [`default_offset`](OnsetStrength::default_offset) of the source | [`with_offset`](Self::with_offset) |
/// | Minimum distance | 50 ms | [`with_minimum_distance`](Self::with_minimum_distance) |
///
/// Windows are rounded to the nearest hop and cut to 15 hops on each side, so a short hop shortens the longest window. The maximum window reaches at least one hop on each side, so that a long hop does not make two neighbouring values both peaks. The average window reaches at least one hop before the peak, so that the mean is not the peak itself. Onsets wait in a queue of 8 until [`next_onset`](Self::next_onset) reads them. When the queue is full, the oldest one is dropped and counted in [`lost`](Self::lost).
///
/// The envelope is the series of values of the source, read with [`source`](Self::source). Choose the source with this table.
///
/// | Source | Finds | Misses | Needs | Cost for each hop |
/// |---|---|---|---|---|
/// | [`EnergyStrength`] | Any sound that starts from silence or rises in level: 50 of 50 tones from -6 to -30 dBFS, from silence or over quieter noise, and 50 of 50 clicks down to an amplitude of 0.005. No false onset in white noise | A pitch step at a steady level: 0 of 50. A note over a chord: 8 to 15 of 50 found | Nothing | One logarithm |
/// | [`SpectralFlux`](crate::SpectralFlux) | The same tones from silence: 50 of 50. A pitch step at a steady level: at least 39, 47 and 50 of 50 fifths with 256, 512 and 1024 points. A note over a chord: at least 32, 40 and 41 of 50 | A pitch step smaller than about 2 bins, a note close to a tone of the chord, a note 15 dB below a sustained sound, clicks of amplitude 0.005. White noise gives a few false onsets each minute with 256 points | The `fft` feature | One FFT, two passes over the bins in `f32` and one logarithm |
///
/// Both give false onsets when steady tones beat. [`EnergyStrength`] gives 33 to 48 in 10 s for 4 of 8 steady chords. [`SpectralFlux`](crate::SpectralFlux) gives none for these chords, but up to 12 each second for two tones of equal level closer than about half a bin.
///
/// The numbers are the lowest of at least 8 runs at 16 kHz with the default settings, with a chord of three tones, each as loud as the note. [`SpectralFlux`](crate::SpectralFlux) lists its other limits.
///
/// ```
/// use nanoaudio_analysis::{EnergyStrength, OnsetDetector, analyze_using};
/// use nanoaudio_dsp::Float;
///
/// let mut detector = OnsetDetector::new(EnergyStrength::new(8000));
/// let mut samples = [0.0f32; 8000];
///
/// for start in [2000, 4000] {
///     samples[start..start + 8].fill(0.5);
/// }
///
/// analyze_using::<Float, _, _>(&samples, 1, &mut detector).unwrap();
///
/// let first = detector.next_onset().unwrap();
/// assert!(first.position.abs_diff(2000) <= 40);
/// let second = detector.next_onset().unwrap();
/// assert!(second.position.abs_diff(4000) <= 40);
/// assert_eq!(detector.next_onset(), None);
/// assert_eq!(detector.onsets(), 2);
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OnsetDetector<S> {
    source: S,
    peaks: Peaks,
    before_maximum: Duration,
    after_maximum: Duration,
    before_average: Duration,
    after_average: Duration,
    distance: Duration,
    seen: u64,
    onsets: u64,
    lost: u64,
    queue: [Onset; QUEUE],
    head: u8,
    length: u8,
}

impl<S: OnsetStrength> OnsetDetector<S> {
    /// Creates a detector that picks the peaks of `source`, with the default settings.
    pub fn new(source: S) -> Self {
        let offset = source.default_offset();
        let mut detector = Self {
            source,
            peaks: Peaks::new(offset),
            before_maximum: Duration::from_millis(30),
            after_maximum: Duration::from_millis(30),
            before_average: Duration::from_millis(100),
            after_average: Duration::from_millis(30),
            distance: Duration::from_millis(50),
            seen: 0,
            onsets: 0,
            lost: 0,
            queue: [Onset::default(); QUEUE],
            head: 0,
            length: 0,
        };

        detector.refresh();
        detector
    }

    /// Sets the maximum window: a peak is the largest value from `before` before it to `after` after it.
    pub fn with_maximum_window(mut self, before: Duration, after: Duration) -> Self {
        self.before_maximum = before;
        self.after_maximum = after;
        self.refresh();
        self
    }

    /// Sets the average window: a peak must exceed the mean of the values from `before` before it to `after` after it, plus the offset.
    pub fn with_average_window(mut self, before: Duration, after: Duration) -> Self {
        self.before_average = before;
        self.after_average = after;
        self.refresh();
        self
    }

    /// Sets the offset added to the mean, in the unit of the values of the source. A negative or NaN offset counts as 0.
    ///
    /// A larger offset finds fewer and stronger onsets.
    pub fn with_offset(mut self, offset: f32) -> Self {
        self.peaks.offset = offset.max(0.0);
        self
    }

    /// Sets the least time between two onsets, rounded to the nearest hop, with at least one hop.
    ///
    /// A peak closer than that to the last onset is dropped.
    pub fn with_minimum_distance(mut self, distance: Duration) -> Self {
        self.distance = distance;
        self.refresh();
        self
    }

    fn refresh(&mut self) {
        let hops = |duration: Duration| {
            let hops = duration.as_secs_f64() * self.source.sample_rate() as f64
                / self.source.hop().max(1) as f64;

            (hops + 0.5) as u32
        };
        let limited = |duration: Duration| hops(duration).min(LIMIT as u32) as u8;

        self.peaks.before_maximum = limited(self.before_maximum).max(1);
        self.peaks.after_maximum = limited(self.after_maximum).max(1);
        self.peaks.before_average = limited(self.before_average).max(1);
        self.peaks.after_average = limited(self.after_average);
        self.peaks.distance = hops(self.distance).max(1);
    }

    /// Returns the source of the envelope.
    pub const fn source(&self) -> &S {
        &self.source
    }

    /// Returns the offset of the threshold.
    pub const fn offset(&self) -> f32 {
        self.peaks.offset
    }

    /// Returns the number of frames that the detector waits after a peak before it reports the onset.
    ///
    /// The source can add a delay of its own.
    pub fn latency(&self) -> u64 {
        self.peaks.after_maximum.max(self.peaks.after_average) as u64 * self.source.hop() as u64
    }

    /// Returns the number of onsets found, read or not.
    pub const fn onsets(&self) -> u64 {
        self.onsets
    }

    /// Returns the number of onsets dropped because the queue was full.
    pub const fn lost(&self) -> u64 {
        self.lost
    }

    /// Returns the number of onsets waiting to be read.
    pub const fn pending(&self) -> usize {
        self.length as usize
    }

    /// Reads the oldest onset that was not read yet.
    pub fn next_onset(&mut self) -> Option<Onset> {
        if self.length == 0 {
            return None;
        }

        let onset = self.queue[self.head as usize];

        self.head = (self.head + 1) % QUEUE as u8;
        self.length -= 1;

        Some(onset)
    }

    /// Forgets every frame analyzed and every onset, keeping the settings.
    pub fn reset(&mut self) {
        self.source.reset();
        self.peaks = Peaks {
            offset: self.peaks.offset,
            ..Peaks::new(0.0)
        };
        self.refresh();
        self.seen = 0;
        self.onsets = 0;
        self.lost = 0;
        self.head = 0;
        self.length = 0;
    }

    #[inline(never)]
    fn update(&mut self) {
        let Some((index, strength)) = self.peaks.push(self.source.strength()) else {
            return;
        };
        let onset = Onset {
            position: self.source.position(index),
            strength,
        };

        self.onsets += 1;

        if self.length as usize == QUEUE {
            self.head = (self.head + 1) % QUEUE as u8;
            self.length -= 1;
            self.lost += 1;
        }

        self.queue[(self.head as usize + self.length as usize) % QUEUE] = onset;
        self.length += 1;
    }
}

impl<R, S> Analyzer<R> for OnsetDetector<S>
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
pub(crate) mod testing {
    extern crate std;

    use std::vec::Vec;

    use nanoaudio_core::Sample;
    use nanoaudio_dsp::{Fixed, Float, Representation, analyze_using};

    use super::*;

    pub const RATE: u32 = 8000;

    pub struct Random(pub u64);

    impl Random {
        pub fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        /// Returns a value from -1 to 1.
        pub fn signed(&mut self) -> f32 {
            (self.next() >> 40) as f32 / (1u64 << 23) as f32 - 1.0
        }
    }

    /// Adds a sine of `frequency` Hz, with the phase of the frame 0, to `length` frames from `start`.
    pub fn tone(signal: &mut [f32], start: usize, length: usize, frequency: f32, amplitude: f32) {
        for (index, value) in signal.iter_mut().enumerate().skip(start).take(length) {
            let phase = 2.0 * core::f64::consts::PI * frequency as f64 * index as f64 / RATE as f64;

            *value += amplitude * phase.sin() as f32;
        }
    }

    /// Adds a burst of 16 frames of noise at `start`.
    pub fn click(signal: &mut [f32], start: usize, random: &mut Random) {
        for value in &mut signal[start..start + 16] {
            *value += 0.5 * random.signed();
        }
    }

    /// Applies a linear attack and a linear release, in frames, to `signal`.
    #[cfg(feature = "fft")]
    pub fn envelope(signal: &mut [f32], attack: usize, release: usize) {
        let length = signal.len();

        for (index, value) in signal.iter_mut().enumerate() {
            *value *= (index as f32 / attack as f32)
                .min((length - index) as f32 / release as f32)
                .min(1.0);
        }
    }

    /// Runs `detector` over `signal` with one channel in blocks of 256 frames, and returns the onsets in order.
    pub fn detect<R, T, S>(mut detector: OnsetDetector<S>, signal: &[T]) -> Vec<Onset>
    where
        R: Representation,
        T: Sample,
        S: OnsetStrength + Analyzer<R>,
    {
        let mut onsets = Vec::new();

        for block in signal.chunks(256) {
            analyze_using::<R, _, _>(block, 1, &mut detector).unwrap();
            onsets.extend(core::iter::from_fn(|| detector.next_onset()));
        }

        assert_eq!(detector.lost(), 0);

        onsets
    }

    /// Converts `signal` to 16 bits.
    pub fn quantize(signal: &[f32]) -> Vec<i16> {
        signal
            .iter()
            .map(|value| (value * 32767.0) as i16)
            .collect()
    }

    pub fn detect_float<S: OnsetStrength + Analyzer<Float>>(
        detector: OnsetDetector<S>,
        signal: &[f32],
    ) -> Vec<Onset> {
        detect::<Float, _, _>(detector, signal)
    }

    pub fn detect_fixed<S: OnsetStrength + Analyzer<Fixed>>(
        detector: OnsetDetector<S>,
        signal: &[f32],
    ) -> Vec<Onset> {
        detect::<Fixed, _, _>(detector, &quantize(signal))
    }

    /// Checks that `onsets` are within `tolerance` frames of `expected`, one for each.
    pub fn assert_positions(onsets: &[Onset], expected: &[usize], tolerance: u64) {
        let positions: Vec<u64> = onsets.iter().map(|onset| onset.position).collect();
        let near =
            |(position, expected): (&u64, &usize)| position.abs_diff(*expected as u64) <= tolerance;

        assert!(
            positions.len() == expected.len() && positions.iter().zip(expected).all(near),
            "{positions:?} against {expected:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use nanoaudio_core::Format;
    use nanoaudio_dsp::{Stream, analyze_bytes_using, analyze_using, samples_using};

    use super::testing::*;
    use super::*;

    /// One hop of `EnergyStrength` at 8 kHz, 10 ms.
    const HOP: u64 = 80;
    /// The tolerance for the position of an onset: half a hop.
    const TOLERANCE: u64 = HOP / 2;

    fn detector() -> OnsetDetector<EnergyStrength> {
        OnsetDetector::new(EnergyStrength::new(RATE))
    }

    fn both(signal: &[f32], expected: &[usize], tolerance: u64) {
        assert_positions(&detect_float(detector(), signal), expected, tolerance);
        assert_positions(&detect_fixed(detector(), signal), expected, tolerance);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn finds_clicks_bursts_and_notes_without_silence() {
        let mut random = Random(1);
        let mut signal = [[0.0f32; 16000]; 4];
        let clicks = [2000, 4100, 6333, 9000, 12001, 14500];
        let bursts = [1600, 4001, 6400, 8800, 11205, 13600];
        let notes = [1000, 3000, 5000, 7000, 9000, 11000, 13000];
        let quiet = [2003, 4411, 6807, 9100, 12013, 14231];

        for start in clicks {
            click(&mut signal[0], start, &mut random);
        }

        for start in bursts {
            tone(&mut signal[1], start, 1200, 440.0, 0.5);
        }

        // The tone is only about 8 dB louder than the background: the rise can come a block late.
        signal[3]
            .iter_mut()
            .for_each(|value| *value = 0.05 * random.signed());

        for start in quiet {
            tone(&mut signal[3], start, 1200, 440.0, 0.1);
        }

        // Each note decays by 22 dB before the next one starts, with no silence between.
        for (note, start) in notes.iter().enumerate() {
            let mut pluck = [0.0f32; 2000];

            tone(&mut pluck, 0, 2000, 300.0 + 70.0 * note as f32, 0.8);

            for (index, value) in pluck.iter().enumerate() {
                signal[2][start + index] += value * libm::expf(-(index as f32) / 800.0);
            }
        }

        both(&signal[0], &clicks, TOLERANCE);
        both(&signal[1], &bursts, TOLERANCE);
        both(&signal[2], &notes, TOLERANCE);
        both(&signal[3], &quiet, HOP + TOLERANCE);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn steady_sounds_have_no_onset() {
        let mut random = Random(2);
        let mut signal = [[0.0f32; 16000]; 4];

        tone(&mut signal[0], 0, 16000, 440.0, 0.5);
        tone(&mut signal[1], 0, 16000, 1000.0, 1.0);
        signal[2]
            .iter_mut()
            .for_each(|value| *value = 0.3 * random.signed());

        for signal in &signal {
            both(signal, &[], 0);
        }
    }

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
            (10, 80, 440)
        );
        assert_eq!((fixed.strength(), float.strength()), (0.0, 0.0));
        assert_eq!(fixed.position(u64::MAX), u64::MAX);

        fixed.reset();
        assert_eq!(fixed, EnergyStrength::new(RATE));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn settings() {
        let mut signal = [0.0f32; 8000];
        let mut random = Random(3);
        let narrow =
            || detector().with_maximum_window(Duration::from_millis(10), Duration::from_millis(10));
        let ms = Duration::from_millis;

        click(&mut signal, 2000, &mut random);
        click(&mut signal, 2240, &mut random);

        assert_positions(&detect_float(detector(), &signal), &[2000], TOLERANCE);
        assert_positions(&detect_float(narrow(), &signal), &[2000], TOLERANCE);
        assert_positions(
            &detect_float(narrow().with_minimum_distance(ms(20)), &signal),
            &[2000, 2240],
            TOLERANCE,
        );
        assert!(detect_float(detector().with_offset(1000.0), &signal).is_empty());

        assert_eq!(detector().with_offset(f32::NAN).offset(), 0.0);
        assert_eq!(detector().offset(), 3.0);
        assert_eq!(detector().latency(), 3 * HOP);
        assert_eq!(
            detector()
                .with_maximum_window(ms(0), ms(0))
                .with_average_window(ms(0), ms(0))
                .latency(),
            HOP
        );
        assert_eq!(
            narrow().with_maximum_window(ms(0), ms(5000)).latency(),
            15 * HOP
        );

        let source = EnergyStrength::new(RATE);
        // This hop is longer than both windows: each keeps one value before the peak.
        let long = OnsetDetector::new(source.with_hop(ms(250)));

        assert_positions(&detect_float(long, &signal), &[3000], 0);
        assert_eq!(source.with_hop(ms(25)).hop(), 200);
        assert_eq!(source.with_hop(ms(0)).hop(), 1);
        assert_eq!(source.with_hop(Duration::MAX).hop(), u32::MAX);
        assert_eq!(EnergyStrength::new(0).sample_rate(), 1);
        assert_eq!(source.with_floor(f32::NAN).floor(), -80.0);
        assert_eq!(source.with_floor(-1e9).floor(), -200.0);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_full_queue_drops_the_oldest() {
        let mut random = Random(4);
        let mut signal = [0.0f32; 40000];
        let starts: Vec<usize> = (1..=12).map(|index| index * 3000).collect();
        let mut detector = detector();

        for start in &starts {
            click(&mut signal, *start, &mut random);
        }

        analyze_using::<Float, _, _>(&signal, 1, &mut detector).unwrap();

        assert_eq!(
            (detector.onsets(), detector.lost(), detector.pending()),
            (12, 4, 8)
        );

        for start in &starts[4..] {
            assert!(
                detector
                    .next_onset()
                    .unwrap()
                    .position
                    .abs_diff(*start as u64)
                    <= TOLERANCE
            );
        }

        assert_eq!(detector.next_onset(), None);

        detector.reset();
        analyze_using::<Float, _, _>(&signal[..4000], 1, &mut detector).unwrap();
        assert_eq!(
            (detector.onsets(), detector.lost(), detector.pending()),
            (1, 0, 1)
        );
    }

    /// Picks the peaks of `values` at once, as librosa `peak_pick` does.
    fn reference(values: &[f32], peaks: &Peaks) -> Vec<(u64, f32)> {
        let after = peaks.after_maximum.max(peaks.after_average) as usize;
        let mut found: Vec<(u64, f32)> = Vec::new();

        for index in 0..values.len().saturating_sub(after) {
            let window = |before: u8, after: u8| {
                &values[index.saturating_sub(before as usize)..=index + after as usize]
            };
            let average = window(peaks.before_average, peaks.after_average);
            let mean = average.iter().fold(0.0, |sum, value| sum + value) / average.len() as f32;
            let value = values[index];
            let far = |(last, _): &(u64, f32)| index as u64 - last >= peaks.distance as u64;

            if value > 0.0
                && window(peaks.before_maximum, peaks.after_maximum)
                    .iter()
                    .all(|other| value >= *other)
                && value >= mean + peaks.offset
                && found.last().is_none_or(far)
            {
                found.push((index as u64, value));
            }
        }

        found
    }

    #[test]
    fn peak_picking_matches_a_batch_reference() {
        let mut random = Random(5);

        for round in 0..if cfg!(miri) { 10 } else { 300 } {
            let mut window = || (random.next() % 16) as u8;
            let mut peaks = Peaks {
                before_maximum: window(),
                after_maximum: window(),
                before_average: window(),
                after_average: window(),
                distance: 1 + (random.next() % 12) as u32,
                ..Peaks::new((random.next() % 4) as f32 * 0.25)
            };
            let values: Vec<f32> = (0..200 + round)
                .map(|_| match random.next() % 4 {
                    0 => 0.0,
                    1 => (random.next() % 5) as f32,
                    _ => 8.0 * random.signed().abs() * random.signed().abs(),
                })
                .collect();
            let expected = reference(&values, &peaks);
            let found: Vec<_> = values
                .iter()
                .filter_map(|value| peaks.push(*value))
                .collect();

            assert_eq!(found, expected, "round {round}");
        }
    }

    #[test]
    fn any_input_is_safe() {
        let mut random = Random(6);
        let specials = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX];

        for channels in 0..=9usize {
            let mut float = detector().with_offset(0.0);
            let mut fixed = detector().with_offset(0.0);

            for _ in 0..if cfg!(miri) { 20 } else { 2000 } {
                let floats: Vec<f32> = (0..channels)
                    .map(|_| match random.next() % 3 {
                        0 => specials[(random.next() % 4) as usize],
                        _ => 3.0 * random.signed(),
                    })
                    .collect();
                let integers: Vec<i32> = (0..channels)
                    .map(|_| {
                        [i32::MIN, i32::MAX, random.next() as i32][(random.next() % 3) as usize]
                    })
                    .collect();

                Analyzer::<Float>::analyze(&mut float, &floats);
                Analyzer::<Fixed>::analyze(&mut fixed, &integers);

                for detector in [&float, &fixed] {
                    assert!((0.0..=f32::MAX).contains(&detector.source().strength()));
                }
            }

            while let Some(onset) = float.next_onset() {
                assert!((0.0..=f32::MAX).contains(&onset.strength));
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn works_in_a_pipeline_and_on_bytes() {
        let mut signal = [0.0f32; 8000];
        let mut output = [0.0f32; 8000];
        let mut tapped = detector();
        let mut sliced = detector();

        click(&mut signal, 3000, &mut Random(7));

        samples_using::<Float, _>(&signal, 1)
            .unwrap()
            .tap(&mut tapped)
            .write_samples(&mut output);

        assert_eq!(output, signal);
        assert_positions(&[tapped.next_onset().unwrap()], &[3000], TOLERANCE);

        let bytes: Vec<u8> = quantize(&signal)
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();

        assert_eq!(
            analyze_bytes_using::<Fixed, _>(&bytes, Format::I16, 1, &mut sliced),
            Ok(8000)
        );
        assert_positions(&[sliced.next_onset().unwrap()], &[3000], TOLERANCE);
    }
}
