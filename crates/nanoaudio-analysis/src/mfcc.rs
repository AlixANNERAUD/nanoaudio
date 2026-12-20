use core::f64::consts::PI;

use nanoaudio_core::{Error, Result};
use nanoaudio_dsp::{Analyzer, Float};

use crate::{Points, Size, math};

/// The constants of the mel scale of the HTK, the one that `tf.signal` uses.
const BREAK_FREQUENCY: f64 = 700.0;
const MEL_SCALE: f64 = 1127.0;

/// The [`Mfcc`] of the MLPerf Tiny keyword spotting benchmark: frames of 640 samples, a 1024-point transform, 40 mel bands and 10 coefficients.
///
/// [`Mfcc::new`] gives its parameters for audio at 16 kHz: a hop of 320 samples, bands from 20 Hz to 4 kHz and a log offset of `1e-6`.
pub type KeywordSpottingMfcc = Mfcc<640, 1024, 40, 10>;

/// Computes mel-frequency cepstral coefficients (MFCC) with the `fft` feature, the way `tf.signal` does, in `f32`.
///
/// The type parameters are the number of samples of a frame, `FRAME`, the number of points of the transform, `POINTS`, 256, 512 or 1024 and at least `FRAME`, the number of mel bands, `BANDS`, and the number of coefficients to keep, `COEFFICIENTS`, at most `BANDS`. A call to [`new`](Self::new) on a type that breaks one of these rules does not compile.
///
/// This page calls each window of `FRAME` samples a frame, as `tf.signal` does. [`blocks`](Self::blocks) counts them, as [`Spectrum::blocks`](crate::Spectrum::blocks) counts its windows.
///
/// For each frame, the analyzer does the steps of the training pipeline of the MLPerf Tiny keyword spotting model, which `tf.signal` defines:
///
/// 1. It multiplies the `FRAME` samples by a periodic Hann window, and pads them with zeros to `POINTS` points. `tf.signal.hann_window` uses the denominator `FRAME - 1` instead of `FRAME` for an odd `FRAME`, and so does this analyzer.
/// 2. It computes the magnitude, not the power, of the `POINTS / 2 + 1` bins of the real transform of the signal. The samples are the values of the audio, between -1 and 1 for a full-scale signal.
/// 3. It sums the magnitudes of the bins in `BANDS` triangular bands, equally spaced on the mel scale of the HTK, `1127 · ln(1 + f / 700)`, between the lower and the upper edge. Each triangle has the height 1, and starts and ends at the centres of its neighbours. The bin at 0 Hz is in no band.
/// 4. It adds the log offset to the band sums and takes the natural logarithm: the log-mel spectrum.
/// 5. It applies the first `COEFFICIENTS` rows of the type-II discrete cosine transform of the log-mel spectrum, scaled by `sqrt(2 / BANDS)` for every row, the row 0 included. This is the scale of `tf.signal.mfccs_from_log_mel_spectrograms`, which is not the orthonormal scale of the transform.
///
/// The output matches `tf.signal`, not the front end of TensorFlow Lite for Microcontrollers, which computes other features. The tests compare it with reference vectors that `tf.signal` wrote, and state the error.
///
/// The first frame is ready after `FRAME` samples, and each following frame after `hop` more samples, so that one second of audio at 16 kHz gives 49 frames with the [`KeywordSpottingMfcc`] parameters. The tail that does not fill a frame is dropped, as with `pad_end=False`. An application that classifies a window of frames keeps its own ring of coefficient vectors.
///
/// Feed samples with [`push`](Self::push) or [`process`](Self::process), or plug the analyzer into a pipeline with `tap`: it is an [`Analyzer`] that mixes the channels of each frame, or reads one channel after [`with_channel`](Self::with_channel). To transform one frame of samples that you already hold, call [`compute`](Self::compute).
///
/// A NaN or infinite sample makes the coefficients of the frames that contain it NaN or infinite. It does not affect later frames.
///
/// The analyzer holds two tables of `FRAME` values, the window and the last samples, one table of `POINTS / 2 + 1` values, the position of each bin on the mel scale, and one table of `COEFFICIENTS · BANDS` values, the cosine transform. [`new`](Self::new) and the builder methods that change the bands compute these tables, with about `POINTS / 2` logarithms and `FRAME + COEFFICIENTS · BANDS` cosines. Each frame also needs `POINTS` values of stack, and costs one real transform of `POINTS` points, `POINTS / 2` square roots and `BANDS` logarithms.
///
/// For [`KeywordSpottingMfcc`] this is 8.7 KiB of RAM, 8864 bytes on a 64-bit host, and a little over 4 KiB of stack.
///
/// ```
/// use nanoaudio_analysis::KeywordSpottingMfcc;
///
/// let mut mfcc = KeywordSpottingMfcc::new(16000);
/// let mut count = 0;
///
/// // One second of silence: 49 frames. Each band holds only the log offset.
/// mfcc.process(&[0.0; 16000], |coefficients| {
///     count += 1;
///     assert!((coefficients[0] - 80.0f32.sqrt() * 1e-6f32.ln()).abs() < 1e-3);
///     assert!(coefficients[1..].iter().all(|value| value.abs() < 1e-3));
/// });
///
/// assert_eq!(count, 49);
/// assert_eq!(mfcc.blocks(), 49);
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct Mfcc<
    const FRAME: usize,
    const POINTS: usize,
    const BANDS: usize,
    const COEFFICIENTS: usize,
> where
    Points<POINTS>: Size,
{
    window: [f32; FRAME],
    samples: [f32; FRAME],
    positions: <Points<POINTS> as Size>::Bins<f32>,
    transform: [[f32; BANDS]; COEFFICIENTS],
    coefficients: [f32; COEFFICIENTS],
    sample_rate: u32,
    lower_edge: f32,
    upper_edge: f32,
    log_offset: f32,
    position: usize,
    pending: usize,
    hop: usize,
    blocks: u64,
    channel: Option<u8>,
}

impl<const FRAME: usize, const POINTS: usize, const BANDS: usize, const COEFFICIENTS: usize>
    Mfcc<FRAME, POINTS, BANDS, COEFFICIENTS>
where
    Points<POINTS>: Size,
{
    const VALID: () = {
        assert!(FRAME >= 1, "a frame needs at least one sample");
        assert!(FRAME <= POINTS, "a frame must fit in the transform");
        assert!(BANDS >= 1, "at least one mel band is needed");
        assert!(
            COEFFICIENTS >= 1 && COEFFICIENTS <= BANDS,
            "the coefficients must be between 1 and the number of bands"
        );
    };

    /// Creates an analyzer for audio at `sample_rate`, with the parameters of the MLPerf Tiny keyword spotting benchmark.
    ///
    /// The hop is `FRAME / 2` samples, which is 320 for [`KeywordSpottingMfcc`]. The bands go from 20 Hz to 4 kHz, which [`with_band_edges`](Self::with_band_edges) can change, and the log offset is `1e-6`. The upper edge is limited to half the sample rate, so below 8 kHz the default upper edge of 4 kHz goes down. `tf.signal` refuses an upper edge above half the sample rate, so at these rates no `tf.signal` call gives the same features. The analyzer mixes all channels until [`with_channel`](Self::with_channel) selects one.
    ///
    /// A `sample_rate` of 0 counts as 1.
    pub fn new(sample_rate: u32) -> Self {
        let () = Self::VALID;
        let mut mfcc = Self {
            window: [0.0; FRAME],
            samples: [0.0; FRAME],
            positions: Points::<POINTS>::bins(-1.0),
            transform: [[0.0; BANDS]; COEFFICIENTS],
            coefficients: [0.0; COEFFICIENTS],
            sample_rate: sample_rate.max(1),
            lower_edge: 20.0,
            upper_edge: 4000.0,
            log_offset: 1e-6,
            position: 0,
            pending: FRAME,
            hop: (FRAME / 2).max(1),
            blocks: 0,
            channel: None,
        };

        mfcc.fill_window();
        mfcc.fill_transform();
        mfcc.set_band_edges(20.0, 4000.0);
        mfcc
    }

    /// Computes a frame every `samples` samples, at least 1, instead of every `FRAME / 2`.
    ///
    /// A hop longer than `FRAME` skips the samples between two frames. The first frame still waits for `FRAME` samples. Call it before you feed samples: it restarts the wait for the first frame.
    pub fn with_hop(mut self, samples: usize) -> Self {
        self.hop = samples.max(1);
        self.pending = FRAME;
        self
    }

    /// Sets the lower and the upper edge of the mel bands, in Hz.
    ///
    /// The lower edge is the start of the first triangle, and the upper edge the end of the last. Both are limited to 0 Hz and half the sample rate, and the upper edge is raised to the lower edge. A NaN counts as 0. If the two edges are equal, every band is empty and holds only the log offset.
    pub fn with_band_edges(mut self, lower: f32, upper: f32) -> Self {
        self.set_band_edges(lower, upper);
        self
    }

    /// Sets the value that is added to each band sum before the logarithm, `1e-6` by default.
    ///
    /// It is raised to [`f32::MIN_POSITIVE`] if it is not above it, so that the logarithm stays finite for a silent band. A NaN counts as [`f32::MIN_POSITIVE`].
    pub fn with_log_offset(mut self, offset: f32) -> Self {
        self.log_offset = offset.max(f32::MIN_POSITIVE);
        self
    }

    /// Analyzes only the channel at `channel`, counted from 0, instead of the mean of all channels.
    ///
    /// A frame without that channel counts as silence. It has an effect only on the [`Analyzer`] interface.
    pub const fn with_channel(mut self, channel: u8) -> Self {
        self.channel = Some(channel);
        self
    }

    /// Returns the sample rate, in Hz.
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns the number of samples between two frames.
    pub const fn hop(&self) -> usize {
        self.hop
    }

    /// Returns the lower edge of the mel bands, in Hz, after the limits of [`with_band_edges`](Self::with_band_edges).
    pub const fn lower_edge(&self) -> f32 {
        self.lower_edge
    }

    /// Returns the upper edge of the mel bands, in Hz, after the limits of [`with_band_edges`](Self::with_band_edges).
    pub const fn upper_edge(&self) -> f32 {
        self.upper_edge
    }

    /// Returns the value added to each band sum before the logarithm.
    pub const fn log_offset(&self) -> f32 {
        self.log_offset
    }

    /// Returns the number of frames of `FRAME` samples completed since the start or the last [`reset`](Self::reset).
    ///
    /// The coefficients change only when it does, so it tells when to read them again.
    pub const fn blocks(&self) -> u64 {
        self.blocks
    }

    /// Returns the coefficients of the last completed frame, all 0 before the first.
    pub const fn coefficients(&self) -> &[f32; COEFFICIENTS] {
        &self.coefficients
    }

    /// Forgets every sample fed, as if newly created. The parameters stay.
    pub fn reset(&mut self) {
        self.samples = [0.0; FRAME];
        self.coefficients = [0.0; COEFFICIENTS];
        self.position = 0;
        self.pending = FRAME;
        self.blocks = 0;
    }

    /// Returns the coefficients of one frame of `FRAME` samples, without the state of the analyzer.
    ///
    /// Returns [`Error::InvalidParameter`] if `frame` does not hold exactly `FRAME` samples.
    pub fn compute(&self, frame: &[f32]) -> Result<[f32; COEFFICIENTS]> {
        let log_mel = self.log_mel(frame)?;

        Ok(self.cepstrum(&log_mel))
    }

    /// Returns the log-mel spectrum of one frame of `FRAME` samples: the band sums after the log offset and the logarithm, before the cosine transform.
    ///
    /// Returns [`Error::InvalidParameter`] if `frame` does not hold exactly `FRAME` samples.
    pub fn log_mel(&self, frame: &[f32]) -> Result<[f32; BANDS]> {
        if frame.len() != FRAME {
            return Err(Error::InvalidParameter);
        }

        Ok(self.spectrum(frame, &[]))
    }

    /// Feeds one sample and returns the coefficients if it completes a frame.
    ///
    /// The returned array is the same as [`coefficients`](Self::coefficients).
    pub fn push(&mut self, sample: f32) -> Option<&[f32; COEFFICIENTS]> {
        self.samples[self.position] = sample;
        self.position += 1;

        if self.position == FRAME {
            self.position = 0;
        }

        self.pending -= 1;

        if self.pending != 0 {
            return None;
        }

        self.pending = self.hop;
        self.complete();
        Some(&self.coefficients)
    }

    /// Feeds `samples` and calls `on_frame` with the coefficients of each frame that they complete, in order.
    ///
    /// The result does not depend on how the samples are split between calls.
    pub fn process(&mut self, samples: &[f32], mut on_frame: impl FnMut(&[f32; COEFFICIENTS])) {
        for sample in samples {
            if let Some(coefficients) = self.push(*sample) {
                on_frame(coefficients);
            }
        }
    }

    fn complete(&mut self) {
        let (newer, older) = self.samples.split_at(self.position);
        let log_mel = self.spectrum(older, newer);

        self.coefficients = self.cepstrum(&log_mel);
        self.blocks += 1;
    }

    /// Computes the log-mel spectrum of the frame `first` followed by `second`.
    fn spectrum(&self, first: &[f32], second: &[f32]) -> [f32; BANDS] {
        let mut buffer = [0.0f32; POINTS];

        for ((slot, weight), sample) in buffer
            .iter_mut()
            .zip(&self.window)
            .zip(first.iter().chain(second))
        {
            *slot = *weight * *sample;
        }

        let bins = Points::<POINTS>::transform(&mut buffer);
        let positions = self.positions.as_ref();
        let last = POINTS / 2;
        let mut bands = [0.0f32; BANDS];

        for (index, position) in positions.iter().enumerate().skip(1) {
            let position = *position;

            // The comparison is false for a NaN. A position at or below 0, or at or above BANDS + 1, is outside the bands.
            if !(position > 0.0 && position < BANDS as f32 + 1.0) {
                continue;
            }

            // The transform stores the real part of the Nyquist bin in the imaginary part of the DC bin.
            let magnitude = if index == last {
                bins[0].im.abs()
            } else {
                math::sqrtf(bins[index].re * bins[index].re + bins[index].im * bins[index].im)
            };
            let whole = position as usize;
            let fraction = position - whole as f32;

            // The triangle of the band `k` has its centre at the position `k + 1`.
            if whole >= 1 {
                bands[whole - 1] += magnitude * (1.0 - fraction);
            }

            if whole < BANDS {
                bands[whole] += magnitude * fraction;
            }
        }

        bands.map(|band| libm::logf(band + self.log_offset))
    }

    fn cepstrum(&self, log_mel: &[f32; BANDS]) -> [f32; COEFFICIENTS] {
        self.transform.map(|row| {
            row.iter()
                .zip(log_mel)
                .fold(0.0, |sum, (cosine, value)| sum + cosine * value)
        })
    }

    /// Fills the periodic Hann window of `tf.signal.hann_window`.
    fn fill_window(&mut self) {
        // The denominator of an odd length is `FRAME - 1`: this is how tf.signal computes it.
        let denominator = FRAME - FRAME % 2;

        for (index, weight) in self.window.iter_mut().enumerate() {
            *weight = if denominator == 0 {
                1.0
            } else {
                (0.5 - 0.5 * libm::cos(2.0 * PI * index as f64 / denominator as f64)) as f32
            };
        }
    }

    /// Fills the first rows of the type-II cosine transform, scaled by `sqrt(2 / BANDS)`.
    fn fill_transform(&mut self) {
        let scale = math::sqrt(2.0 / BANDS as f64);

        for (coefficient, row) in self.transform.iter_mut().enumerate() {
            for (band, cosine) in row.iter_mut().enumerate() {
                let angle = PI / BANDS as f64 * (band as f64 + 0.5) * coefficient as f64;

                *cosine = (scale * libm::cos(angle)) as f32;
            }
        }
    }

    /// Sets the edges, with their limits, and the position of each bin on the mel scale.
    ///
    /// The position of a bin is its distance from the lower edge, in spacings between the centres of two bands. The triangle of the band `k` has the weight `1 - |position - (k + 1)|`, or 0 if that is negative.
    fn set_band_edges(&mut self, lower: f32, upper: f32) {
        let nyquist = self.sample_rate as f64 / 2.0;
        let lower = non_negative(lower).min(nyquist);
        let upper = non_negative(upper).min(nyquist).max(lower);
        let first = mel(lower);
        let spacing = (mel(upper) - first) / (BANDS + 1) as f64;

        self.lower_edge = lower as f32;
        self.upper_edge = upper as f32;

        for (index, position) in self.positions.as_mut().iter_mut().enumerate() {
            let frequency = index as f64 * self.sample_rate as f64 / POINTS as f64;

            *position = if spacing > 0.0 {
                ((mel(frequency) - first) / spacing) as f32
            } else {
                -1.0
            };
        }
    }
}

/// Returns `value`, or 0 for a negative value or a NaN.
fn non_negative(value: f32) -> f64 {
    if value > 0.0 { value as f64 } else { 0.0 }
}

/// Converts a frequency in Hz to the mel scale of the HTK.
fn mel(frequency: f64) -> f64 {
    MEL_SCALE * libm::log(1.0 + frequency / BREAK_FREQUENCY)
}

impl<const FRAME: usize, const POINTS: usize, const BANDS: usize, const COEFFICIENTS: usize>
    Analyzer<Float> for Mfcc<FRAME, POINTS, BANDS, COEFFICIENTS>
where
    Points<POINTS>: Size,
{
    /// Feeds the sample of the selected channel, or the mean of the channels, where `frame` holds one sample for each channel.
    #[inline]
    fn analyze(&mut self, frame: &[f32]) {
        let sample = match self.channel {
            Some(channel) => frame.get(channel as usize).copied().unwrap_or(0.0),
            None if frame.is_empty() => 0.0,
            None => frame.iter().sum::<f32>() / frame.len() as f32,
        };

        self.push(sample);
    }
}
