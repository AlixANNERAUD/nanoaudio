#![no_std]
#![warn(missing_docs)]
#![doc = include_str!("../README.md")]

use core::marker::PhantomData;

use nanoaudio_core::codec::{Decoder, Encoder, Progress, Seek, SeekRequest};
use nanoaudio_core::slices::{as_chunks, as_chunks_mut};
use nanoaudio_core::{Configuration, Error, Result, Sample};

/// Samples per channel in a slice, coded together in 8 bytes.
pub const QOA_SLICE_LENGTH: usize = 20;
/// Slices per channel in a full frame.
pub const QOA_SLICES_PER_FRAME: usize = 256;
/// Samples per channel in a full frame. Only the last frame of a file can be shorter.
pub const QOA_FRAME_LENGTH: usize = QOA_SLICE_LENGTH * QOA_SLICES_PER_FRAME;
/// The highest sample rate a frame header can store, in Hz.
pub const QOA_MAXIMUM_SAMPLE_RATE: u32 = 0xFF_FFFF;

const MAGIC: [u8; 4] = *b"qoaf";
const FILE_HEADER_SIZE: usize = 8;
const FRAME_HEADER_SIZE: usize = 8;
const CHANNEL_STATE_SIZE: usize = 16;
const SLICE_SIZE: usize = 8;
const LMS_LENGTH: usize = 4;
const SCALE_FACTORS: usize = 16;

const QUANTIZE: [u8; 17] = [7, 7, 7, 5, 5, 3, 3, 1, 0, 0, 2, 2, 4, 4, 6, 6, 6];

const RECIPROCALS: [i32; SCALE_FACTORS] = [
    65536, 9363, 3121, 1457, 781, 475, 311, 216, 156, 117, 90, 71, 57, 47, 39, 32,
];

const DEQUANTIZE: [[i32; 8]; SCALE_FACTORS] = [
    [1, -1, 3, -3, 5, -5, 7, -7],
    [5, -5, 18, -18, 32, -32, 49, -49],
    [16, -16, 53, -53, 95, -95, 147, -147],
    [34, -34, 113, -113, 203, -203, 315, -315],
    [63, -63, 210, -210, 378, -378, 588, -588],
    [104, -104, 345, -345, 621, -621, 966, -966],
    [158, -158, 528, -528, 950, -950, 1477, -1477],
    [228, -228, 760, -760, 1368, -1368, 2128, -2128],
    [316, -316, 1053, -1053, 1895, -1895, 2947, -2947],
    [422, -422, 1405, -1405, 2529, -2529, 3934, -3934],
    [548, -548, 1828, -1828, 3290, -3290, 5117, -5117],
    [696, -696, 2320, -2320, 4176, -4176, 6496, -6496],
    [868, -868, 2893, -2893, 5207, -5207, 8099, -8099],
    [1064, -1064, 3548, -3548, 6386, -6386, 9933, -9933],
    [1286, -1286, 4288, -4288, 7718, -7718, 12005, -12005],
    [1536, -1536, 5120, -5120, 9216, -9216, 14336, -14336],
];

const RECONSTRUCT: [[i16; 17]; SCALE_FACTORS] = {
    let mut table = [[0; 17]; SCALE_FACTORS];
    let mut scale_factor = 0;

    while scale_factor < SCALE_FACTORS {
        let mut index = 0;

        while index < 17 {
            table[scale_factor][index] = DEQUANTIZE[scale_factor][QUANTIZE[index] as usize] as i16;
            index += 1;
        }

        scale_factor += 1;
    }

    table
};

/// Returns the size in bytes of a frame holding `samples` samples per channel, headers included.
pub const fn qoa_frame_size(channels: u8, samples: usize) -> usize {
    let channels = channels as usize;
    let slices = samples.div_ceil(QOA_SLICE_LENGTH);

    FRAME_HEADER_SIZE + CHANNEL_STATE_SIZE * channels + SLICE_SIZE * slices * channels
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Lms {
    history: [i32; LMS_LENGTH],
    weights: [i32; LMS_LENGTH],
}

impl Lms {
    const INITIAL: Self = Self {
        history: [0; LMS_LENGTH],
        weights: [0, 0, -(1 << 13), 1 << 14],
    };

    #[inline(always)]
    fn predict(&self, partial: i32) -> i32 {
        partial.wrapping_add(self.history[3].wrapping_mul(self.weights[3])) >> 13
    }

    #[inline(always)]
    fn partial(&self) -> i32 {
        let [h0, h1, h2, _] = self.history;
        let [w0, w1, w2, _] = self.weights;

        h0.wrapping_mul(w0)
            .wrapping_add(h1.wrapping_mul(w1))
            .wrapping_add(h2.wrapping_mul(w2))
    }

    #[inline(always)]
    fn update(&mut self, sample: i32, residual: i32) {
        let delta = residual >> 4;
        let [h0, h1, h2, h3] = self.history;
        let [w0, w1, w2, w3] = self.weights;

        self.weights = [
            w0.wrapping_add((delta ^ (h0 >> 31)).wrapping_sub(h0 >> 31)),
            w1.wrapping_add((delta ^ (h1 >> 31)).wrapping_sub(h1 >> 31)),
            w2.wrapping_add((delta ^ (h2 >> 31)).wrapping_sub(h2 >> 31)),
            w3.wrapping_add((delta ^ (h3 >> 31)).wrapping_sub(h3 >> 31)),
        ];
        self.history = [h1, h2, h3, sample];
    }

    #[inline]
    fn penalty(&self) -> i32 {
        let [w0, w1, w2, w3] = self.weights;
        let energy = w0
            .wrapping_mul(w0)
            .wrapping_add(w1.wrapping_mul(w1))
            .wrapping_add(w2.wrapping_mul(w2))
            .wrapping_add(w3.wrapping_mul(w3));

        ((energy >> 18) - 0x8FF).max(0)
    }

    fn read(bytes: &[u8; CHANNEL_STATE_SIZE]) -> Self {
        let mut lms = Self::INITIAL;

        for index in 0..LMS_LENGTH {
            lms.history[index] =
                i16::from_be_bytes([bytes[index * 2], bytes[index * 2 + 1]]) as i32;
            lms.weights[index] =
                i16::from_be_bytes([bytes[8 + index * 2], bytes[8 + index * 2 + 1]]) as i32;
        }

        lms
    }

    fn write(&self, bytes: &mut [u8; CHANNEL_STATE_SIZE]) {
        for index in 0..LMS_LENGTH {
            bytes[index * 2..index * 2 + 2]
                .copy_from_slice(&(self.history[index] as i16).to_be_bytes());
            bytes[8 + index * 2..8 + index * 2 + 2]
                .copy_from_slice(&(self.weights[index] as i16).to_be_bytes());
        }
    }
}

#[inline]
fn clamp_i16(value: i32) -> i32 {
    value.clamp(i16::MIN as i32, i16::MAX as i32)
}

#[inline]
fn divide(value: i32, scale_factor: usize) -> i32 {
    let quotient = value
        .wrapping_mul(RECIPROCALS[scale_factor])
        .wrapping_add(1 << 15)
        >> 16;

    quotient + value.signum() - quotient.signum()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Stage {
    FileHeader,
    FrameHeader,
    Slices,
    End,
}

/// A QOA decoder.
///
/// Everything is read from the stream: the sample rate and channel count, up to 8, are known once the first frame header is decoded. Each call decodes whole slices of 20 samples per channel, to `i16` or any other [`Sample`] format. Files written as streams, with an unknown length, are supported.
///
/// `MAXIMUM_CHANNELS` sizes the per-channel state, 32 bytes per channel, and the smallest output buffer. [`new`](Self::new) keeps room for 8 channels; [`new_limited`](Self::new_limited) on `QoaDecoder<S, 1>` or `QoaDecoder<S, 2>` keeps a mono or stereo decoder smaller. A stream with more channels is rejected with [`Error::TooManyChannels`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QoaDecoder<
    S: Sample = i16,
    const MAXIMUM_CHANNELS: usize = { nanoaudio_core::MAXIMUM_CHANNELS },
> {
    stage: Stage,
    total: Option<u32>,
    remaining: u32,
    sample_rate: u32,
    channels: u8,
    frame_remaining: usize,
    lms: [Lms; MAXIMUM_CHANNELS],
    finishing: bool,
    skip: usize,
    sample: PhantomData<S>,
}

impl<S: Sample> QoaDecoder<S> {
    /// Creates a decoder waiting for the file header.
    pub const fn new() -> Self {
        Self::new_limited()
    }
}

impl<S: Sample, const MAXIMUM_CHANNELS: usize> QoaDecoder<S, MAXIMUM_CHANNELS> {
    /// Like [`new`](QoaDecoder::new), with room for `MAXIMUM_CHANNELS` channels.
    ///
    /// Fails to compile unless `MAXIMUM_CHANNELS` is between 1 and 8.
    pub const fn new_limited() -> Self {
        const {
            assert!(
                MAXIMUM_CHANNELS >= 1 && MAXIMUM_CHANNELS <= nanoaudio_core::MAXIMUM_CHANNELS,
                "the maximum channel count must be between 1 and 8"
            );
        }

        Self {
            stage: Stage::FileHeader,
            total: None,
            remaining: 0,
            sample_rate: 0,
            channels: 0,
            frame_remaining: 0,
            lms: [Lms::INITIAL; MAXIMUM_CHANNELS],
            finishing: false,
            skip: 0,
            sample: PhantomData,
        }
    }

    /// Returns to the state of a new decoder, to decode another file.
    pub fn reset(&mut self) {
        *self = Self::new_limited();
    }

    /// Returns the number of samples per channel declared in the file header, `Some(0)` for a stream of unknown length, or `None` before the header is read.
    pub const fn samples(&self) -> Option<u32> {
        self.total
    }

    /// Returns whether the file header declares an unknown length.
    pub const fn is_streaming(&self) -> bool {
        matches!(self.total, Some(0))
    }

    fn read_file_header(&mut self, input: &[u8]) -> Result<Option<Progress>> {
        if input.len() < FILE_HEADER_SIZE {
            return Ok(None);
        }

        if input[..4] != MAGIC {
            return Err(Error::InvalidHeader);
        }

        let samples = u32::from_be_bytes([input[4], input[5], input[6], input[7]]);

        self.total = Some(samples);
        self.remaining = samples;
        self.stage = Stage::FrameHeader;

        Ok(Some(Progress::new(FILE_HEADER_SIZE, 0)))
    }

    fn read_frame_header(&mut self, input: &[u8]) -> Result<Option<Progress>> {
        let Some(header) = input.first_chunk::<FRAME_HEADER_SIZE>() else {
            return Ok(None);
        };

        let header = u64::from_be_bytes(*header);
        let channels = (header >> 56) as u8;
        let sample_rate = ((header >> 32) & 0xFF_FFFF) as u32;
        let samples = ((header >> 16) & 0xFFFF) as usize;
        let size = (header & 0xFFFF) as usize;

        if channels as usize > MAXIMUM_CHANNELS {
            return Err(Error::TooManyChannels);
        }

        if channels == 0
            || sample_rate == 0
            || samples == 0
            || samples > QOA_FRAME_LENGTH
            || size != qoa_frame_size(channels, samples)
        {
            return Err(Error::InvalidData);
        }

        if !self.is_streaming() {
            let remaining = self.remaining as usize;

            if (self.channels != 0
                && (channels != self.channels || sample_rate != self.sample_rate))
                || samples > remaining
                || (samples < QOA_FRAME_LENGTH && samples != remaining)
            {
                return Err(Error::InvalidData);
            }
        }

        let header_size = FRAME_HEADER_SIZE + CHANNEL_STATE_SIZE * channels as usize;

        if input.len() < header_size {
            return Ok(None);
        }

        let states = &input[FRAME_HEADER_SIZE..header_size];

        for (lms, state) in self
            .lms
            .iter_mut()
            .zip(as_chunks::<_, CHANNEL_STATE_SIZE>(states).0)
        {
            *lms = Lms::read(state);
        }

        self.channels = channels;
        self.sample_rate = sample_rate;
        self.frame_remaining = samples;
        self.stage = Stage::Slices;

        Ok(Some(Progress::new(header_size, 0)))
    }

    fn read_slices(&mut self, input: &[u8], output: &mut [S]) -> Option<Progress> {
        let channels = self.channels as usize;
        let length = self.frame_remaining.min(QOA_SLICE_LENGTH);
        let size = SLICE_SIZE * channels;

        if input.len() < size || output.len() < length * channels {
            return None;
        }

        for (channel, (bytes, state)) in as_chunks::<_, SLICE_SIZE>(&input[..size])
            .0
            .iter()
            .zip(&mut self.lms)
            .enumerate()
        {
            let mut lms = *state;
            let mut slice = u64::from_be_bytes(*bytes);
            let scale_factor = (slice >> 60) as usize;
            slice <<= 4;

            let mut partial = lms.partial();

            for frame in output[..length * channels].chunks_exact_mut(channels) {
                let predicted = lms.predict(partial);
                let quantized = (slice >> 61) as usize;
                let dequantized = DEQUANTIZE[scale_factor][quantized];
                let reconstructed = clamp_i16(predicted.wrapping_add(dequantized));

                frame[channel] = (reconstructed as i16).convert();
                slice <<= 3;
                lms.update(reconstructed, dequantized);
                partial = lms.partial();
            }

            *state = lms;
        }

        self.frame_remaining -= length;

        if !self.is_streaming() {
            self.remaining -= length as u32;
        }

        let mut produced = length * channels;

        if self.skip != 0 {
            let discarded = self.skip.min(length);

            output.copy_within(discarded * channels..produced, 0);
            self.skip -= discarded;
            produced -= discarded * channels;
        }

        if self.frame_remaining == 0 {
            self.stage = if !self.is_streaming() && self.remaining == 0 {
                Stage::End
            } else {
                Stage::FrameHeader
            };
        }

        Some(Progress::new(size, produced))
    }

    fn step(&mut self, input: &[u8], output: &mut [S]) -> Result<Option<Progress>> {
        match self.stage {
            Stage::FileHeader => self.read_file_header(input),
            Stage::FrameHeader => self.read_frame_header(input),
            Stage::Slices => Ok(self.read_slices(input, output)),
            Stage::End => Ok(None),
        }
    }

    fn ended(&self) -> bool {
        match self.stage {
            Stage::End => true,
            Stage::FrameHeader => self.is_streaming() && self.channels != 0,
            Stage::FileHeader | Stage::Slices => false,
        }
    }
}

impl<S: Sample> Default for QoaDecoder<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: Sample, const MAXIMUM_CHANNELS: usize> Decoder for QoaDecoder<S, MAXIMUM_CHANNELS> {
    type Sample = S;

    /// Returns the stream configuration once a frame header has been read.
    fn configuration(&self) -> Option<Configuration> {
        (self.channels != 0).then(|| Configuration::new(self.sample_rate, self.channels, S::FORMAT))
    }

    /// One slice for `MAXIMUM_CHANNELS` channels, 160 samples by default, as the channel count is only known from the stream.
    fn minimum_output(&self) -> usize {
        QOA_SLICE_LENGTH * MAXIMUM_CHANNELS
    }

    /// Marks the end of the input: once no more progress can be made, `decode` returns [`Error::Incomplete`] if the file stopped before its end.
    fn finish(&mut self) {
        self.finishing = true;
    }

    /// Decodes as many slices as `input` and `output` hold, reading the file and frame headers as they come.
    ///
    /// Returns [`Error::BufferTooSmall`] if `output` is shorter than [`Decoder::minimum_output`], [`Error::InvalidHeader`] if the file does not start with `qoaf`, and [`Error::InvalidData`] or [`Error::TooManyChannels`] for an invalid frame header.
    fn decode(&mut self, input: &[u8], output: &mut [S]) -> Result<Progress> {
        if output.len() < self.minimum_output() {
            return Err(Error::BufferTooSmall);
        }

        let mut progress = Progress::default();

        while let Some(step) = self.step(
            &input[progress.consumed..],
            &mut output[progress.produced..],
        )? {
            progress.consumed += step.consumed;
            progress.produced += step.produced;
        }

        if progress.is_stalled() && self.finishing && !self.ended() {
            return Err(Error::Incomplete);
        }

        Ok(progress)
    }
}

impl<S: Sample, const MAXIMUM_CHANNELS: usize> Seek for QoaDecoder<S, MAXIMUM_CHANNELS> {
    /// Seeks to `frame`, counted per channel from the start of the audio.
    ///
    /// QOA frames are independent and all but the last hold 5120 samples per channel, so the decoder resumes at the QOA frame holding `frame`, at a byte offset counted from the start of the file, and drops the samples before it: the result is sample-exact. It needs a decoded frame header first and returns [`Error::Incomplete`] otherwise, except for frame 0, which resets the decoder. Past the end of a file of known length, it returns [`Error::InvalidParameter`].
    ///
    /// ```
    /// use nanoaudio_core::codec::{Decoder, Encoder, Seek};
    /// use nanoaudio_qoa::{QoaDecoder, QoaEncoder};
    ///
    /// let mut file = [0u8; 4096];
    /// let mut encoder = QoaEncoder::<i16>::new(16_000, 1, 6_000).unwrap();
    /// let written = encoder.encode(&[0; 6_000], &mut file).unwrap().produced;
    /// let file = &file[..written];
    ///
    /// let mut decoder = QoaDecoder::<i16>::new();
    /// let mut output = [0i16; 160];
    /// decoder.decode(file, &mut output).unwrap();
    ///
    /// let request = decoder.seek(5_500).unwrap();
    /// let progress = decoder.decode(&file[request.byte_offset as usize..], &mut output).unwrap();
    ///
    /// assert_eq!(request.skip_frames, 380);
    /// assert_eq!(progress.produced, 160);
    /// ```
    fn seek(&mut self, frame: u64) -> Result<SeekRequest> {
        let total = match self.total {
            Some(total) if self.channels != 0 => total,
            _ if frame == 0 => {
                self.reset();

                return Ok(SeekRequest::default());
            }
            _ => return Err(Error::Incomplete),
        };

        let streaming = total == 0;

        if !streaming && frame > total as u64 {
            return Err(Error::InvalidParameter);
        }

        let length = QOA_FRAME_LENGTH as u64;
        let index = frame / length;
        let mut skip = (frame % length) as usize;
        let mut byte_offset = index
            .checked_mul(qoa_frame_size(self.channels, QOA_FRAME_LENGTH) as u64)
            .and_then(|offset| offset.checked_add(FILE_HEADER_SIZE as u64))
            .ok_or(Error::InvalidParameter)?;

        self.frame_remaining = 0;
        self.finishing = false;

        if !streaming && frame == total as u64 {
            if skip != 0 {
                byte_offset += qoa_frame_size(self.channels, skip) as u64;
            }

            skip = 0;
            self.remaining = 0;
            self.stage = Stage::End;
        } else {
            if !streaming {
                self.remaining = total - (index * length) as u32;
            }

            self.stage = Stage::FrameHeader;
        }

        self.skip = skip;

        Ok(SeekRequest {
            byte_offset,
            skip_frames: skip as u32,
        })
    }
}

/// A QOA encoder.
///
/// Writes the file header, then frames of up to 5120 samples per channel, each split into slices of 20. Takes up to 8 interleaved channels as `i16` or any other [`Sample`] format, converted to 16-bit. For every slice it tries the 16 scale factors and keeps the best, so encoding takes 15 to 20 times longer than decoding.
///
/// `MAXIMUM_CHANNELS` sizes the per-channel state, 33 bytes per channel. [`new`](Self::new) keeps room for 8 channels; [`new_limited`](Self::new_limited) on `QoaEncoder<S, 1>` or `QoaEncoder<S, 2>` keeps a mono or stereo encoder smaller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QoaEncoder<
    S: Sample = i16,
    const MAXIMUM_CHANNELS: usize = { nanoaudio_core::MAXIMUM_CHANNELS },
> {
    stage: Stage,
    total: u32,
    remaining: u32,
    sample_rate: u32,
    channels: u8,
    frame_remaining: usize,
    lms: [Lms; MAXIMUM_CHANNELS],
    previous_scale_factors: [u8; MAXIMUM_CHANNELS],
    finishing: bool,
    sample: PhantomData<S>,
}

impl<S: Sample> QoaEncoder<S> {
    /// Creates an encoder for `samples` samples per channel, or for a stream of unknown length if `samples` is 0.
    ///
    /// With a known length, the encoder stops after that many samples. With an unknown one, it only writes full frames until [`flush`](Encoder::flush) is called.
    ///
    /// Returns [`Error::TooManyChannels`] for 0 or more than 8 channels, and [`Error::InvalidParameter`] if `sample_rate` is 0 or above [`QOA_MAXIMUM_SAMPLE_RATE`].
    pub fn new(sample_rate: u32, channels: u8, samples: u32) -> Result<Self> {
        Self::new_limited(sample_rate, channels, samples)
    }
}

impl<S: Sample, const MAXIMUM_CHANNELS: usize> QoaEncoder<S, MAXIMUM_CHANNELS> {
    /// Like [`new`](QoaEncoder::new), with room for `MAXIMUM_CHANNELS` channels.
    ///
    /// Returns [`Error::TooManyChannels`] for 0 or more than `MAXIMUM_CHANNELS` channels. Fails to compile unless `MAXIMUM_CHANNELS` is between 1 and 8.
    pub fn new_limited(sample_rate: u32, channels: u8, samples: u32) -> Result<Self> {
        const {
            assert!(
                MAXIMUM_CHANNELS >= 1 && MAXIMUM_CHANNELS <= nanoaudio_core::MAXIMUM_CHANNELS,
                "the maximum channel count must be between 1 and 8"
            );
        }

        if channels == 0 || channels as usize > MAXIMUM_CHANNELS {
            return Err(Error::TooManyChannels);
        }

        if sample_rate == 0 || sample_rate > QOA_MAXIMUM_SAMPLE_RATE {
            return Err(Error::InvalidParameter);
        }

        Ok(Self {
            stage: Stage::FileHeader,
            total: samples,
            remaining: samples,
            sample_rate,
            channels,
            frame_remaining: 0,
            lms: [Lms::INITIAL; MAXIMUM_CHANNELS],
            previous_scale_factors: [0; MAXIMUM_CHANNELS],
            finishing: false,
            sample: PhantomData,
        })
    }

    /// Returns the number of samples per channel written in the file header, 0 for a stream of unknown length.
    pub const fn samples(&self) -> u32 {
        self.total
    }

    /// Returns whether the length is unknown.
    pub const fn is_streaming(&self) -> bool {
        self.total == 0
    }

    /// Returns whether the last frame has been written: every declared sample is encoded, or a flushed stream got an empty input.
    pub const fn is_finished(&self) -> bool {
        matches!(self.stage, Stage::End)
    }

    fn write_file_header(&mut self, output: &mut [u8]) -> Option<Progress> {
        if output.len() < FILE_HEADER_SIZE {
            return None;
        }

        output[..4].copy_from_slice(&MAGIC);
        output[4..FILE_HEADER_SIZE].copy_from_slice(&self.total.to_be_bytes());
        self.stage = Stage::FrameHeader;

        Some(Progress::new(0, FILE_HEADER_SIZE))
    }

    fn frame_length(&self, input: &[S]) -> Option<usize> {
        let channels = self.channels as usize;

        if !self.is_streaming() {
            return Some((self.remaining as usize).min(QOA_FRAME_LENGTH));
        }

        if input.len() >= QOA_FRAME_LENGTH * channels {
            Some(QOA_FRAME_LENGTH)
        } else if self.finishing {
            Some(input.len() / channels)
        } else {
            None
        }
    }

    fn write_frame_header(&mut self, input: &[S], output: &mut [u8]) -> Option<Progress> {
        let channels = self.channels as usize;
        let header_size = FRAME_HEADER_SIZE + CHANNEL_STATE_SIZE * channels;
        let length = self.frame_length(input)?;

        if length == 0 {
            self.stage = Stage::End;

            return None;
        }

        if output.len() < header_size {
            return None;
        }

        let header = (self.channels as u64) << 56
            | (self.sample_rate as u64) << 32
            | (length as u64) << 16
            | qoa_frame_size(self.channels, length) as u64;

        output[..FRAME_HEADER_SIZE].copy_from_slice(&header.to_be_bytes());

        let states = &mut output[FRAME_HEADER_SIZE..header_size];

        for (state, lms) in as_chunks_mut::<_, CHANNEL_STATE_SIZE>(states)
            .0
            .iter_mut()
            .zip(&self.lms)
        {
            lms.write(state);
        }

        self.previous_scale_factors = [0; MAXIMUM_CHANNELS];
        self.frame_remaining = length;
        self.stage = Stage::Slices;

        Some(Progress::new(0, header_size))
    }

    fn encode_slice(&mut self, channel: usize, input: &[S]) -> u64 {
        let channels = self.channels as usize;
        let start = self.lms[channel];
        let mut best_rank = u64::MAX;
        let mut best_slice = 0;
        let mut best_lms = start;
        let mut best_scale_factor = 0;

        for offset in 0..SCALE_FACTORS {
            let scale_factor =
                (offset + self.previous_scale_factors[channel] as usize) % SCALE_FACTORS;
            let mut lms = start;
            let mut partial = lms.partial();
            let mut slice = scale_factor as u64;
            let mut rank = 0u64;

            for frame in input.chunks_exact(channels) {
                let sample = frame[channel].convert::<i16>() as i32;
                let predicted = lms.predict(partial);
                let residual = sample.wrapping_sub(predicted);
                let scaled = divide(residual, scale_factor).clamp(-8, 8);
                let quantized = QUANTIZE[(scaled + 8) as usize];
                let dequantized = RECONSTRUCT[scale_factor][(scaled + 8) as usize] as i32;
                let reconstructed = clamp_i16(predicted.wrapping_add(dequantized));
                let penalty = lms.penalty();
                let error = (sample - reconstructed) as i64;

                rank = rank
                    .wrapping_add((error * error) as u64)
                    .wrapping_add((penalty * penalty) as u64);

                if rank > best_rank {
                    break;
                }

                lms.update(reconstructed, dequantized);
                partial = lms.partial();
                slice = (slice << 3) | quantized as u64;
            }

            if rank < best_rank {
                best_rank = rank;
                best_slice = slice;
                best_lms = lms;
                best_scale_factor = scale_factor;
            }
        }

        self.previous_scale_factors[channel] = best_scale_factor as u8;
        self.lms[channel] = best_lms;

        let length = input.len() / channels;

        best_slice << ((QOA_SLICE_LENGTH - length) * 3)
    }

    fn write_slices(&mut self, input: &[S], output: &mut [u8]) -> Option<Progress> {
        let channels = self.channels as usize;
        let length = self.frame_remaining.min(QOA_SLICE_LENGTH);
        let size = SLICE_SIZE * channels;

        if input.len() < length * channels || output.len() < size {
            return None;
        }

        let input = &input[..length * channels];

        for (channel, bytes) in as_chunks_mut::<_, SLICE_SIZE>(&mut output[..size])
            .0
            .iter_mut()
            .enumerate()
        {
            *bytes = self.encode_slice(channel, input).to_be_bytes();
        }

        self.frame_remaining -= length;

        if !self.is_streaming() {
            self.remaining -= length as u32;
        }

        if self.frame_remaining == 0 && !self.is_streaming() && self.remaining == 0 {
            self.stage = Stage::End;
        } else if self.frame_remaining == 0 {
            self.stage = Stage::FrameHeader;
        }

        Some(Progress::new(length * channels, size))
    }

    fn step(&mut self, input: &[S], output: &mut [u8]) -> Option<Progress> {
        match self.stage {
            Stage::FileHeader => self.write_file_header(output),
            Stage::FrameHeader => self.write_frame_header(input, output),
            Stage::Slices => self.write_slices(input, output),
            Stage::End => None,
        }
    }
}

impl<S: Sample, const MAXIMUM_CHANNELS: usize> Encoder for QoaEncoder<S, MAXIMUM_CHANNELS> {
    type Sample = S;

    fn configuration(&self) -> Configuration {
        Configuration::new(self.sample_rate, self.channels, S::FORMAT)
    }

    /// One slice, 20 samples per channel, or a full frame of 5120 samples per channel for a stream that has not been flushed.
    fn minimum_input(&self) -> usize {
        let frames = if self.is_streaming() && !self.finishing {
            QOA_FRAME_LENGTH
        } else {
            QOA_SLICE_LENGTH
        };

        frames * self.channels as usize
    }

    /// A frame header with the state of each channel: 8 bytes plus 16 per channel.
    fn minimum_output(&self) -> usize {
        FRAME_HEADER_SIZE + CHANNEL_STATE_SIZE * self.channels as usize
    }

    /// Ends a stream of unknown length: from then on, input left after the full frames becomes a last, shorter frame, and an empty input finishes the stream. Files of known length do not need it.
    fn flush(&mut self) {
        self.finishing = true;
    }

    /// Encodes as many slices as `input` and `output` hold, writing the file and frame headers as they come.
    ///
    /// Returns [`Error::BufferTooSmall`] if `output` is shorter than [`Encoder::minimum_output`].
    fn encode(&mut self, input: &[S], output: &mut [u8]) -> Result<Progress> {
        if output.len() < self.minimum_output() {
            return Err(Error::BufferTooSmall);
        }

        let mut progress = Progress::default();

        while let Some(step) = self.step(
            &input[progress.consumed..],
            &mut output[progress.produced..],
        ) {
            progress.consumed += step.consumed;
            progress.produced += step.produced;
        }

        Ok(progress)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;
    use nanoaudio_core::MAXIMUM_CHANNELS;

    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn sample(&mut self) -> i16 {
            self.next() as i16
        }

        fn value(&mut self) -> i32 {
            match self.next() % 4 {
                0 => self.next() as i32,
                1 => self.sample() as i32,
                2 => (self.next() % 33) as i32 - 16,
                _ => [i32::MIN, i32::MAX, i16::MIN as i32, i16::MAX as i32, 0]
                    [(self.next() % 5) as usize],
            }
        }
    }

    fn reference_predict(lms: &Lms) -> i32 {
        lms.history
            .iter()
            .zip(&lms.weights)
            .fold(0i32, |sum, (history, weight)| {
                sum.wrapping_add(history.wrapping_mul(*weight))
            })
            >> 13
    }

    fn reference_update(lms: &mut Lms, sample: i32, residual: i32) {
        let delta = residual >> 4;

        for (weight, history) in lms.weights.iter_mut().zip(&lms.history) {
            *weight = weight.wrapping_add(if *history < 0 { -delta } else { delta });
        }

        lms.history.copy_within(1.., 0);
        lms.history[LMS_LENGTH - 1] = sample;
    }

    fn reference_penalty(lms: &Lms) -> i32 {
        let energy = lms.weights.iter().fold(0i32, |sum, weight| {
            sum.wrapping_add(weight.wrapping_mul(*weight))
        });

        ((energy >> 18) - 0x8FF).max(0)
    }

    fn reference_encode(input: &[i16], sample_rate: u32, channels: usize) -> Vec<u8> {
        let frames = input.len() / channels;
        let mut output = Vec::new();
        let mut lms = [Lms::INITIAL; MAXIMUM_CHANNELS];

        output.extend_from_slice(&MAGIC);
        output.extend_from_slice(&(frames as u32).to_be_bytes());

        for start in (0..frames).step_by(QOA_FRAME_LENGTH) {
            let length = (frames - start).min(QOA_FRAME_LENGTH);
            let header = (channels as u64) << 56
                | (sample_rate as u64) << 32
                | (length as u64) << 16
                | qoa_frame_size(channels as u8, length) as u64;
            let mut previous = [0usize; MAXIMUM_CHANNELS];

            output.extend_from_slice(&header.to_be_bytes());

            for state in &lms[..channels] {
                let mut bytes = [0; CHANNEL_STATE_SIZE];

                state.write(&mut bytes);
                output.extend_from_slice(&bytes);
            }

            for slice_start in (start..start + length).step_by(QOA_SLICE_LENGTH) {
                let slice_length = (start + length - slice_start).min(QOA_SLICE_LENGTH);

                for channel in 0..channels {
                    let mut best_rank = u64::MAX;
                    let mut best_slice = 0;
                    let mut best_lms = lms[channel];
                    let mut best_scale_factor = 0;

                    for offset in 0..SCALE_FACTORS {
                        let scale_factor = (offset + previous[channel]) % SCALE_FACTORS;
                        let mut current = lms[channel];
                        let mut slice = scale_factor as u64;
                        let mut rank = 0u64;

                        for index in slice_start..slice_start + slice_length {
                            let sample = input[index * channels + channel] as i32;
                            let predicted = reference_predict(&current);
                            let residual = sample.wrapping_sub(predicted);
                            let scaled = divide(residual, scale_factor).clamp(-8, 8);
                            let quantized = QUANTIZE[(scaled + 8) as usize];
                            let dequantized = DEQUANTIZE[scale_factor][quantized as usize];
                            let reconstructed = clamp_i16(predicted.wrapping_add(dequantized));
                            let penalty = reference_penalty(&current);
                            let error = (sample - reconstructed) as i64;

                            rank = rank
                                .wrapping_add((error * error) as u64)
                                .wrapping_add((penalty * penalty) as u64);

                            if rank > best_rank {
                                break;
                            }

                            reference_update(&mut current, reconstructed, dequantized);
                            slice = (slice << 3) | quantized as u64;
                        }

                        if rank < best_rank {
                            best_rank = rank;
                            best_slice = slice;
                            best_lms = current;
                            best_scale_factor = scale_factor;
                        }
                    }

                    previous[channel] = best_scale_factor;
                    lms[channel] = best_lms;

                    let slice = best_slice << ((QOA_SLICE_LENGTH - slice_length) * 3);

                    output.extend_from_slice(&slice.to_be_bytes());
                }
            }
        }

        output
    }

    fn reference_decode(file: &[u8]) -> Vec<i16> {
        let mut output = Vec::new();
        let mut position = FILE_HEADER_SIZE;

        while position < file.len() {
            let header = u64::from_be_bytes(file[position..position + 8].try_into().unwrap());
            let channels = (header >> 56) as usize;
            let length = ((header >> 16) & 0xFFFF) as usize;
            let mut lms = [Lms::INITIAL; MAXIMUM_CHANNELS];

            position += FRAME_HEADER_SIZE;

            for state in &mut lms[..channels] {
                *state = Lms::read(file[position..position + 16].try_into().unwrap());
                position += CHANNEL_STATE_SIZE;
            }

            for slice_start in (0..length).step_by(QOA_SLICE_LENGTH) {
                let slice_length = (length - slice_start).min(QOA_SLICE_LENGTH);
                let base = output.len();

                output.resize(base + slice_length * channels, 0);

                for (channel, state) in lms[..channels].iter_mut().enumerate() {
                    let mut slice =
                        u64::from_be_bytes(file[position..position + 8].try_into().unwrap());
                    let scale_factor = (slice >> 60) as usize;

                    slice <<= 4;
                    position += SLICE_SIZE;

                    for index in 0..slice_length {
                        let predicted = reference_predict(state);
                        let dequantized = DEQUANTIZE[scale_factor][(slice >> 61) as usize];
                        let reconstructed = clamp_i16(predicted.wrapping_add(dequantized));

                        output[base + index * channels + channel] = reconstructed as i16;
                        slice <<= 3;
                        reference_update(state, reconstructed, dequantized);
                    }
                }
            }
        }

        output
    }

    fn encode(input: &[i16], sample_rate: u32, channels: usize) -> Vec<u8> {
        let frames = input.len() / channels;
        let mut encoder =
            QoaEncoder::<i16>::new(sample_rate, channels as u8, frames as u32).unwrap();
        let mut output = std::vec![0; input.len() * 2 + 1024];
        let progress = encoder.encode(input, &mut output).unwrap();

        assert!(encoder.is_finished());
        assert_eq!(progress.consumed, input.len());
        output.truncate(progress.produced);
        output
    }

    fn decode(file: &[u8]) -> Vec<i16> {
        let mut decoder = QoaDecoder::<i16>::new();
        let mut output = std::vec![0; QOA_FRAME_LENGTH * MAXIMUM_CHANNELS];
        let mut decoded = Vec::new();
        let mut position = 0;

        decoder.finish();

        loop {
            let progress = decoder.decode(&file[position..], &mut output).unwrap();

            if progress.is_stalled() {
                break;
            }

            position += progress.consumed;
            decoded.extend_from_slice(&output[..progress.produced]);
        }

        assert_eq!(position, file.len());
        decoded
    }

    fn signals(random: &mut Random, length: usize) -> [Vec<i16>; 6] {
        [
            (0..length).map(|_| random.sample()).collect(),
            (0..length)
                .map(|index| ((index as f32 * 0.07).sin() * 30_000.0) as i16)
                .collect(),
            (0..length)
                .map(|index| {
                    if index / 7 % 2 == 0 {
                        i16::MAX
                    } else {
                        i16::MIN
                    }
                })
                .collect(),
            (0..length)
                .map(|index| if index % 97 == 0 { i16::MIN } else { 0 })
                .collect(),
            (0..length)
                .map(|index| {
                    ((index as i32 * 37 + (random.next() % 64) as i32) % 4096 - 2048) as i16
                })
                .collect(),
            std::vec![0; length],
        ]
    }

    #[test]
    fn reconstruct_table_matches_dequantize() {
        for (scale_factor, row) in RECONSTRUCT.iter().enumerate() {
            for (index, value) in row.iter().enumerate() {
                assert_eq!(
                    *value as i32,
                    DEQUANTIZE[scale_factor][QUANTIZE[index] as usize]
                );
            }
        }
    }

    #[test]
    fn lms_matches_reference() {
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        let rounds = if cfg!(miri) { 2_000 } else { 1_000_000 };

        for _ in 0..rounds {
            let mut lms = Lms {
                history: core::array::from_fn(|_| random.value()),
                weights: core::array::from_fn(|_| random.value()),
            };
            let mut expected = lms;
            let sample = random.value();
            let residual = random.value();

            assert_eq!(lms.predict(lms.partial()), reference_predict(&expected));
            assert_eq!(lms.penalty(), reference_penalty(&expected));

            lms.update(sample, residual);
            reference_update(&mut expected, sample, residual);

            assert_eq!(lms, expected);
        }
    }

    #[test]
    fn codec_matches_reference() {
        let mut random = Random(0x2545_F491_4F6C_DD1D);
        let frames = if cfg!(miri) {
            45
        } else {
            QOA_FRAME_LENGTH + 47
        };

        for channels in [1, 2, 3, 8] {
            for signal in signals(&mut random, frames * channels) {
                let encoded = encode(&signal, 44_100, channels);

                assert_eq!(encoded, reference_encode(&signal, 44_100, channels));
                assert_eq!(decode(&encoded), reference_decode(&encoded));

                let mut corrupted = encoded.clone();

                for byte in &mut corrupted[FILE_HEADER_SIZE..] {
                    *byte = random.next() as u8;
                }

                let mut position = FILE_HEADER_SIZE;

                while position < corrupted.len() {
                    corrupted[position..position + FRAME_HEADER_SIZE]
                        .copy_from_slice(&encoded[position..position + FRAME_HEADER_SIZE]);
                    position += qoa_frame_size(channels as u8, QOA_FRAME_LENGTH);
                }

                assert_eq!(decode(&corrupted), reference_decode(&corrupted));
            }
        }
    }
}
