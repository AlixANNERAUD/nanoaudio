use core::marker::PhantomData;

use nanoaudio_core::slices::{as_chunks, as_chunks_mut};
use nanoaudio_core::{Error, Format, I24, Result, Sample};

use crate::bytes::Bytes;
use crate::{DefaultRepresentation, Fixed, Float, Representation, RepresentationKind, Volume};

/// Adds `input` multiplied by `volume` to `output`, and returns the number of samples mixed.
///
/// The sum saturates. It uses the [`DefaultRepresentation`] and stops at the end of the shorter slice.
pub fn mix<S: Sample>(output: &mut [S], input: &[S], volume: Volume) -> usize {
    mix_using::<DefaultRepresentation, S>(output, input, volume)
}

/// Like [`mix`], with the representation `R`.
pub fn mix_using<R: Representation, S: Sample>(
    output: &mut [S],
    input: &[S],
    volume: Volume,
) -> usize {
    let count = output.len().min(input.len());

    if volume.is_mute() {
        return count;
    }

    let gain = R::gain(volume);

    for (output, input) in output.iter_mut().zip(input) {
        *output = R::mix_sample(*output, *input, gain);
    }

    count
}

/// Like [`mix`], on little-endian samples in `format`.
pub fn mix_bytes(output: &mut [u8], input: &[u8], format: Format, volume: Volume) -> usize {
    mix_bytes_using::<DefaultRepresentation>(output, input, format, volume)
}

/// Like [`mix_bytes`], with the representation chosen at run time.
pub fn mix_bytes_with(
    kind: RepresentationKind,
    output: &mut [u8],
    input: &[u8],
    format: Format,
    volume: Volume,
) -> usize {
    match kind {
        RepresentationKind::Fixed => mix_bytes_using::<Fixed>(output, input, format, volume),
        RepresentationKind::Float => mix_bytes_using::<Float>(output, input, format, volume),
    }
}

/// Like [`mix_bytes`], with the representation `R`.
pub fn mix_bytes_using<R: Representation>(
    output: &mut [u8],
    input: &[u8],
    format: Format,
    volume: Volume,
) -> usize {
    match format {
        Format::U8 => mix_bytes_typed::<R, u8, 1>(output, input, volume),
        Format::I16 => mix_bytes_typed::<R, i16, 2>(output, input, volume),
        Format::I24 => mix_bytes_typed::<R, I24, 3>(output, input, volume),
        Format::I32 => mix_bytes_typed::<R, i32, 4>(output, input, volume),
        Format::F32 => mix_bytes_typed::<R, f32, 4>(output, input, volume),
    }
}

fn mix_bytes_typed<R: Representation, S: Bytes<SIZE>, const SIZE: usize>(
    output: &mut [u8],
    input: &[u8],
    volume: Volume,
) -> usize {
    let (output, _) = as_chunks_mut::<_, SIZE>(output);
    let (input, _) = as_chunks::<_, SIZE>(input);
    let count = output.len().min(input.len());

    if volume.is_mute() {
        return count;
    }

    let gain = R::gain(volume);

    for (output, input) in output.iter_mut().zip(input) {
        R::mix_sample(S::from_bytes(output), S::from_bytes(input), gain).store(output);
    }

    count
}

/// Fills `output` with silence in `format`.
pub fn fill_silence(output: &mut [u8], format: Format) {
    match format {
        Format::U8 => output.fill(u8::SILENCE),
        Format::I16 | Format::I24 | Format::I32 | Format::F32 => output.fill(0),
    }
}

/// A mixer for `SOURCES` sources, each with its own volume, under a master volume.
///
/// It only holds the volumes: [`clear`](Self::clear) the output, then [`add`](Self::add) each source into it.
///
/// ```
/// use nanoaudio_dsp::{Mixer, Volume};
///
/// let mut mixer = Mixer::<2>::new();
/// mixer.set_volume(1, Volume::from_percent(50)).unwrap();
///
/// let mut output = [0i16; 4];
/// mixer.clear(&mut output);
/// mixer.add(0, &mut output, &[1000; 4]).unwrap();
/// mixer.add(1, &mut output, &[2000; 4]).unwrap();
///
/// assert_eq!(output, [2000; 4]);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mixer<const SOURCES: usize, R: Representation = DefaultRepresentation> {
    volumes: [Volume; SOURCES],
    master: Volume,
    representation: PhantomData<R>,
}

impl<const SOURCES: usize, R: Representation> Mixer<SOURCES, R> {
    /// Creates a mixer with every volume at unity.
    pub const fn new() -> Self {
        Self {
            volumes: [Volume::UNITY; SOURCES],
            master: Volume::UNITY,
            representation: PhantomData,
        }
    }

    /// Returns the representation the mixer processes with.
    pub const fn representation(&self) -> RepresentationKind {
        R::KIND
    }

    /// Returns the number of sources, `SOURCES`.
    pub const fn sources(&self) -> usize {
        SOURCES
    }

    /// Returns the master volume.
    pub const fn master_volume(&self) -> Volume {
        self.master
    }

    /// Sets the master volume, applied on top of every source volume.
    pub fn set_master_volume(&mut self, volume: Volume) {
        self.master = volume;
    }

    /// Returns the volume of `source`, or [`Error::InvalidSource`] if it is out of range.
    pub fn volume(&self, source: usize) -> Result<Volume> {
        self.volumes
            .get(source)
            .copied()
            .ok_or(Error::InvalidSource)
    }

    /// Sets the volume of `source`, or returns [`Error::InvalidSource`] if it is out of range.
    pub fn set_volume(&mut self, source: usize, volume: Volume) -> Result<()> {
        *self.volumes.get_mut(source).ok_or(Error::InvalidSource)? = volume;

        Ok(())
    }

    /// Returns the volume of `source` combined with the master volume, or [`Error::InvalidSource`] if it is out of range.
    pub fn effective_volume(&self, source: usize) -> Result<Volume> {
        Ok(self.volume(source)?.combine(self.master))
    }

    /// Fills `output` with silence.
    pub fn clear<S: Sample>(&self, output: &mut [S]) {
        output.fill(S::SILENCE);
    }

    /// Mixes `input` into `output` at the effective volume of `source`, and returns the number of samples mixed.
    ///
    /// Returns [`Error::InvalidSource`] if `source` is out of range.
    pub fn add<S: Sample>(&self, source: usize, output: &mut [S], input: &[S]) -> Result<usize> {
        Ok(mix_using::<R, S>(
            output,
            input,
            self.effective_volume(source)?,
        ))
    }

    /// Fills `output` with silence in `format`.
    pub fn clear_bytes(&self, output: &mut [u8], format: Format) {
        fill_silence(output, format);
    }

    /// Like [`add`](Self::add), on little-endian samples in `format`.
    pub fn add_bytes(
        &self,
        source: usize,
        output: &mut [u8],
        input: &[u8],
        format: Format,
    ) -> Result<usize> {
        Ok(mix_bytes_using::<R>(
            output,
            input,
            format,
            self.effective_volume(source)?,
        ))
    }
}

impl<const SOURCES: usize, R: Representation> Default for Mixer<SOURCES, R> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytes::testing::{
        FORMATS, GAINS, LENGTH, ROUNDS, assert_same_samples, fill, length,
    };

    fn reference<R: Representation>(
        output: &mut [u8],
        input: &[u8],
        format: Format,
        volume: Volume,
    ) -> usize {
        match format {
            Format::U8 => reference_typed::<R, u8>(output, input, volume),
            Format::I16 => reference_typed::<R, i16>(output, input, volume),
            Format::I24 => reference_typed::<R, I24>(output, input, volume),
            Format::I32 => reference_typed::<R, i32>(output, input, volume),
            Format::F32 => reference_typed::<R, f32>(output, input, volume),
        }
    }

    fn reference_typed<R: Representation, S: Sample>(
        output: &mut [u8],
        input: &[u8],
        volume: Volume,
    ) -> usize {
        let count = (output.len() / S::SIZE).min(input.len() / S::SIZE);

        if volume.is_mute() {
            return count;
        }

        let gain = R::gain(volume);

        for (output, input) in output
            .chunks_exact_mut(S::SIZE)
            .zip(input.chunks_exact(S::SIZE))
        {
            R::mix_sample(S::read_le(output), S::read_le(input), gain).write_le(output);
        }

        count
    }

    fn bytes_match_reference<R: Representation>() {
        let mut input = [0u8; LENGTH];
        let mut expected = [0u8; LENGTH];

        for round in 0..ROUNDS {
            for format in FORMATS {
                for raw in GAINS {
                    let volume = Volume::from_raw(raw);
                    let input = &mut input[..length(round, raw as u64)];
                    let output_length = length(round, raw as u64 + 7);
                    fill(input, format, round, raw as u64);
                    fill(&mut expected, format, round, raw as u64 + 1);
                    let mut actual = expected;

                    assert_eq!(
                        mix_bytes_using::<R>(&mut actual[..output_length], input, format, volume),
                        reference::<R>(&mut expected[..output_length], input, format, volume)
                    );
                    assert_same_samples(&actual, &expected, format);
                }
            }
        }
    }

    #[test]
    fn fixed_bytes_match_reference() {
        bytes_match_reference::<Fixed>();
    }

    #[test]
    fn float_bytes_match_reference() {
        bytes_match_reference::<Float>();
    }

    fn mix_samples<R: Representation>() {
        let mut output = [100i16, i16::MAX, 0];

        assert_eq!(mix_using::<R, _>(&mut output, &[50, 1], Volume::UNITY), 2);
        assert_eq!(output, [150, i16::MAX, 0]);

        assert_eq!(
            mix_using::<R, _>(&mut output, &[100, 100, 100], Volume::from_percent(50)),
            3
        );
        assert_eq!(output, [200, i16::MAX, 50]);
    }

    fn mix_unsigned_bytes<R: Representation>() {
        let mut output = [0u8; 2];
        fill_silence(&mut output, Format::U8);

        assert_eq!(
            mix_bytes_with(
                R::KIND,
                &mut output,
                &[0x90, 0x70],
                Format::U8,
                Volume::UNITY
            ),
            2
        );
        assert_eq!(
            mix_bytes_with(
                R::KIND,
                &mut output,
                &[0x90, 0x70],
                Format::U8,
                Volume::UNITY
            ),
            2
        );
        assert_eq!(output, [0xA0, 0x60]);
    }

    fn mixer_applies_source_and_master_volumes<R: Representation>() {
        let mut mixer = Mixer::<2, R>::new();
        assert_eq!(mixer.representation(), R::KIND);
        mixer.set_volume(0, Volume::from_percent(50)).unwrap();
        mixer.set_master_volume(Volume::from_percent(50));

        let mut output = [1i16; 2];
        mixer.clear(&mut output);

        mixer.add(0, &mut output, &[400, -400]).unwrap();
        mixer.add(1, &mut output, &[1000, 1000]).unwrap();

        assert_eq!(output, [600, 400]);
    }

    #[test]
    fn fixed() {
        mix_samples::<Fixed>();
        mix_unsigned_bytes::<Fixed>();
        mixer_applies_source_and_master_volumes::<Fixed>();
    }

    #[test]
    fn float() {
        mix_samples::<Float>();
        mix_unsigned_bytes::<Float>();
        mixer_applies_source_and_master_volumes::<Float>();
    }

    #[test]
    fn float_mixing_keeps_precision_until_output() {
        let mut output = [0.75f32];

        mix_using::<Float, _>(&mut output, &[0.5], Volume::from_percent(50));

        assert_eq!(output, [1.0]);
    }

    #[test]
    fn mixer_bytes() {
        let mixer = Mixer::<1>::new();
        let mut input = [0u8; 4];
        0.25f32.write_le(&mut input);
        let mut output = [0xFFu8; 4];

        mixer.clear_bytes(&mut output, Format::F32);
        assert_eq!(mixer.add_bytes(0, &mut output, &input, Format::F32), Ok(1));
        assert_eq!(f32::read_le(&output), 0.25);
    }

    #[test]
    fn mixer_rejects_unknown_source() {
        let mut mixer = Mixer::<1>::new();
        let mut output = [0i16; 1];

        assert_eq!(mixer.set_volume(1, Volume::MUTE), Err(Error::InvalidSource));
        assert_eq!(mixer.add(1, &mut output, &[1]), Err(Error::InvalidSource));
    }
}
