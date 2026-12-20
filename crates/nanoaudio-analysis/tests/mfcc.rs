//! Compares `Mfcc` with the reference vectors that `tf.signal` wrote.
//!
//! `tools/mfcc-reference/generate.py` writes the vectors in `tests/mfcc/`. Each file holds the configuration, the 16-bit PCM input, the log-mel spectrum and the MFCC of every frame.

#![cfg(feature = "fft")]

use std::collections::HashMap;

use nanoaudio_analysis::{KeywordSpottingMfcc, Mfcc, Points, Size, analyze_using};
use nanoaudio_core::Error;
use nanoaudio_dsp::Float;

/// The differences allowed between a value and its reference.
///
/// A value passes if it is within `absolute`, and also within `relative` of the reference when the reference is at least 1 in magnitude.
#[derive(Clone, Copy)]
struct Tolerance {
    absolute: f32,
    relative: f32,
}

/// The tolerance for signals with a wide spectrum: noise, and speech-like audio.
///
/// The measured differences are below 3e-5. Both transforms use 32-bit floating point arithmetic with a different order of operations.
const BROADBAND: Tolerance = Tolerance {
    absolute: 1e-4,
    relative: 1e-4,
};

/// The tolerance for pure tones and a chirp.
///
/// Most bands of such a signal hold an energy 5 or 6 orders of magnitude below the peak, close to the rounding noise of a 32-bit transform, so the logarithm of these bands differs between two correct transforms. The log-mel spectrum differs by up to 1.5e-2 between this analyzer and `tf.signal`, and `tf.signal` is itself off by up to 1.1e-2 from a 64-bit computation.
const TONAL: Tolerance = Tolerance {
    absolute: 3e-2,
    relative: 1e-2,
};

struct Case {
    config: HashMap<String, f64>,
    audio: Vec<f32>,
    log_mel: Vec<Vec<f32>>,
    mfcc: Vec<Vec<f32>>,
}

/// Reads a vector file: the `[config]` lines `key value`, then sections that start with `[name ...]` and hold lines of numbers.
fn parse(text: &str) -> Case {
    let mut config = HashMap::new();
    let mut sections: HashMap<String, Vec<Vec<f32>>> = HashMap::new();
    let mut name = String::new();

    for line in text.lines().filter(|line| !line.starts_with('#')) {
        if let Some(header) = line.strip_prefix('[') {
            name = header.split([' ', ']']).next().unwrap().to_string();
        } else if name == "config" {
            let (key, value) = line.split_once(' ').unwrap();

            config.insert(key.to_string(), value.parse().unwrap());
        } else {
            let row = line.split_whitespace().map(|value| value.parse().unwrap());

            sections
                .entry(name.clone())
                .or_default()
                .push(row.collect());
        }
    }

    Case {
        config,
        audio: sections["pcm"]
            .concat()
            .iter()
            .map(|value| value / 32768.0)
            .collect(),
        log_mel: sections.remove("log_mel").unwrap(),
        mfcc: sections.remove("mfcc").unwrap(),
    }
}

/// The largest errors of a comparison.
#[derive(Default, Debug, Clone, Copy)]
struct Errors {
    absolute: f32,
    relative: f32,
}

impl Errors {
    fn max(self, other: Errors) -> Errors {
        Errors {
            absolute: self.absolute.max(other.absolute),
            relative: self.relative.max(other.relative),
        }
    }

    /// Compares `actual` with `expected`, and checks the tolerances.
    fn compare(&mut self, name: &str, actual: &[f32], expected: &[f32], tolerance: Tolerance) {
        assert_eq!(actual.len(), expected.len(), "{name}: length");

        for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
            let difference = (actual - expected).abs();

            assert!(
                difference <= tolerance.absolute,
                "{name}[{index}]: {actual} against {expected}, difference {difference}"
            );
            self.absolute = self.absolute.max(difference);

            if expected.abs() >= 1.0 {
                let relative = difference / expected.abs();

                assert!(
                    relative <= tolerance.relative,
                    "{name}[{index}]: {actual} against {expected}, relative difference {relative}"
                );
                self.relative = self.relative.max(relative);
            }
        }
    }
}

fn analyzer<
    const FRAME: usize,
    const POINTS: usize,
    const BANDS: usize,
    const COEFFICIENTS: usize,
>(
    case: &Case,
) -> Mfcc<FRAME, POINTS, BANDS, COEFFICIENTS>
where
    Points<POINTS>: Size,
{
    assert_eq!(case.config["frame_length"] as usize, FRAME);
    assert_eq!(case.config["fft_length"] as usize, POINTS);
    assert_eq!(case.config["mel_bands"] as usize, BANDS);
    assert_eq!(case.config["coefficients"] as usize, COEFFICIENTS);

    Mfcc::new(case.config["sample_rate"] as u32)
        .with_hop(case.config["frame_step"] as usize)
        .with_band_edges(
            case.config["lower_edge"] as f32,
            case.config["upper_edge"] as f32,
        )
        .with_log_offset(case.config["log_offset"] as f32)
}

/// Runs a case in three ways, with the same results: the frames one by one, the streaming interface and the pipeline interface.
fn check<const FRAME: usize, const POINTS: usize, const BANDS: usize, const COEFFICIENTS: usize>(
    text: &str,
    tolerance: Tolerance,
) -> [Errors; 2]
where
    Points<POINTS>: Size,
{
    let case = parse(text);
    let mfcc = analyzer::<FRAME, POINTS, BANDS, COEFFICIENTS>(&case);
    let hop = mfcc.hop();
    let mut errors = [Errors::default(); 2];
    let frames = case.mfcc.len();

    assert_eq!(
        frames,
        1 + (case.audio.len() - FRAME) / hop,
        "the number of frames of the reference"
    );

    for (index, start) in (0..frames).map(|index| (index, index * hop)) {
        let frame = &case.audio[start..start + FRAME];
        let log_mel = mfcc.log_mel(frame).unwrap();
        let coefficients = mfcc.compute(frame).unwrap();

        errors[0].compare(
            &format!("log-mel of frame {index}"),
            &log_mel,
            &case.log_mel[index],
            tolerance,
        );
        errors[1].compare(
            &format!("coefficients of frame {index}"),
            &coefficients,
            &case.mfcc[index],
            tolerance,
        );
    }

    let mut streamed = analyzer::<FRAME, POINTS, BANDS, COEFFICIENTS>(&case);
    let mut collected = Vec::new();

    streamed.process(&case.audio, |coefficients| {
        collected.push(coefficients.to_vec())
    });

    assert_eq!(collected.len(), frames);
    assert_eq!(streamed.blocks(), frames as u64);
    assert_eq!(
        streamed.coefficients().as_slice(),
        &collected[frames - 1][..]
    );

    // The streaming interface and the one-frame interface run the same code on the same
    // samples, so they agree exactly.
    for (index, coefficients) in collected.iter().enumerate() {
        let start = index * hop;
        let frame = &case.audio[start..start + FRAME];

        assert_eq!(
            coefficients.as_slice(),
            mfcc.compute(frame).unwrap().as_slice(),
            "streaming and one-frame results of frame {index}"
        );
    }

    let mut tapped = analyzer::<FRAME, POINTS, BANDS, COEFFICIENTS>(&case);
    let analyzed = analyze_using::<Float, _, _>(&case.audio, 1, &mut tapped).unwrap();

    assert_eq!(analyzed, case.audio.len());
    assert_eq!(tapped, streamed);

    errors
}

#[test]
fn matches_tf_signal() {
    let keyword_spotting = [
        ("sine", include_str!("mfcc/sine.txt"), TONAL),
        ("chirp", include_str!("mfcc/chirp.txt"), TONAL),
        ("noise", include_str!("mfcc/noise.txt"), BROADBAND),
        ("quiet", include_str!("mfcc/quiet.txt"), BROADBAND),
        ("second", include_str!("mfcc/second.txt"), BROADBAND),
    ];
    let mut reports: Vec<_> = keyword_spotting
        .map(|(name, text, tolerance)| (name, check::<640, 1024, 40, 10>(text, tolerance)))
        .into();

    reports.push((
        "telephone",
        check::<401, 512, 26, 13>(include_str!("mfcc/telephone.txt"), BROADBAND),
    ));

    // Print the errors with `--nocapture`: first the log-mel spectrum, then the coefficients.
    let mut total = [Errors::default(); 2];

    for (name, errors) in reports {
        println!("{name}: {errors:?}");
        total = [total[0].max(errors[0]), total[1].max(errors[1])];
    }

    println!("largest errors: {total:?}");
}

fn all_finite(values: &[f32]) -> bool {
    values.iter().all(|value| value.is_finite())
}

/// Feeds `samples` and returns the coefficients of the completed frames.
fn feed(mfcc: &mut KeywordSpottingMfcc, samples: &[f32]) -> Vec<[f32; 10]> {
    let mut frames = Vec::new();

    mfcc.process(samples, |coefficients| frames.push(*coefficients));
    frames
}

#[test]
fn streams_one_second_in_49_frames_whatever_the_chunks() {
    let audio = parse(include_str!("mfcc/second.txt")).audio;
    let mut whole = KeywordSpottingMfcc::new(16000);
    let expected = feed(&mut whole, &audio);

    assert_eq!((audio.len(), expected.len()), (16000, 49));
    assert_eq!(whole.blocks(), 49);

    for size in [1, 7, 320, 333, 640, 5000] {
        let mut mfcc = KeywordSpottingMfcc::new(16000);
        let actual: Vec<_> = audio
            .chunks(size)
            .flat_map(|chunk| feed(&mut mfcc, chunk))
            .collect();

        assert_eq!(actual, expected, "chunks of {size}");
    }
}

#[test]
fn waits_for_a_full_frame_then_for_each_hop() {
    let mut mfcc = KeywordSpottingMfcc::new(16000);

    assert!((0..639).all(|_| mfcc.push(0.25).is_none()));
    assert_eq!((mfcc.blocks(), mfcc.coefficients()), (0, &[0.0; 10]));
    assert!(mfcc.push(0.25).is_some());
    assert!((0..319).all(|_| mfcc.push(0.25).is_none()));
    assert!(mfcc.push(0.25).is_some());
    assert_eq!(mfcc.blocks(), 2);

    // A reset forgets the samples, and keeps the parameters.
    mfcc.reset();

    assert_eq!((mfcc.blocks(), mfcc.coefficients()), (0, &[0.0; 10]));
    assert!((0..639).all(|_| mfcc.push(0.25).is_none()));
    assert!(mfcc.push(0.25).is_some());
}

#[test]
fn hop_sets_the_frame_rate() {
    for (hop, frames) in [
        (1, 1361),
        (100, 14),
        (320, 5),
        (640, 3),
        (1000, 2),
        (5000, 1),
    ] {
        let mut mfcc = KeywordSpottingMfcc::new(16000).with_hop(hop);

        assert_eq!(feed(&mut mfcc, &[0.1; 2000]).len(), frames, "hop {hop}");
        assert_eq!(mfcc.hop(), hop);
    }

    assert_eq!(KeywordSpottingMfcc::new(16000).with_hop(0).hop(), 1);
}

#[test]
fn silence_holds_the_log_offset() {
    let mfcc = KeywordSpottingMfcc::new(16000).with_log_offset(1e-3);
    let coefficients = mfcc.compute(&[0.0; 640]).unwrap();

    assert_eq!(mfcc.log_mel(&[0.0; 640]).unwrap(), [1e-3f32.ln(); 40]);
    // The first row of the transform sums the 40 bands with the weight sqrt(2 / 40).
    assert!((coefficients[0] - 80.0f32.sqrt() * 1e-3f32.ln()).abs() < 1e-4);
    assert!(coefficients[1..].iter().all(|value| value.abs() < 1e-4));
}

#[test]
fn rejects_a_frame_of_the_wrong_length() {
    let mfcc = KeywordSpottingMfcc::new(16000);

    for length in [0, 1, 639, 641, 1024] {
        let frame = vec![0.0; length];

        assert_eq!(mfcc.compute(&frame), Err(Error::InvalidParameter));
        assert_eq!(mfcc.log_mel(&frame), Err(Error::InvalidParameter));
    }
}

#[test]
fn the_analyzer_mixes_or_selects_channels() {
    let audio = parse(include_str!("mfcc/chirp.txt")).audio;
    let mut mono = KeywordSpottingMfcc::new(16000);

    feed(&mut mono, &audio);

    // Channel 0 holds the signal, and channel 1 holds `scale` times the signal.
    let run = |channel: Option<u8>, scale: f32| {
        let mut mfcc = KeywordSpottingMfcc::new(16000);
        let stereo: Vec<f32> = audio
            .iter()
            .flat_map(|sample| [*sample, scale * sample])
            .collect();

        if let Some(channel) = channel {
            mfcc = mfcc.with_channel(channel);
        }

        analyze_using::<Float, _, _>(&stereo, 2, &mut mfcc).unwrap();
        *mfcc.coefficients()
    };

    // The mean of two identical channels is the channel.
    assert_eq!(run(None, 1.0), *mono.coefficients());
    assert_eq!(run(Some(0), 0.0), *mono.coefficients());
    // A missing channel counts as silence.
    assert_eq!(run(Some(2), 1.0), run(Some(1), 0.0));
    assert_ne!(run(Some(1), 0.0), *mono.coefficients());
}

#[test]
fn parameters_are_limited_without_panicking() {
    let edges = |sample_rate, lower, upper| {
        let mfcc = KeywordSpottingMfcc::new(sample_rate).with_band_edges(lower, upper);

        (mfcc.sample_rate(), mfcc.lower_edge(), mfcc.upper_edge())
    };
    let default = KeywordSpottingMfcc::new(16000);

    assert_eq!((default.lower_edge(), default.upper_edge()), (20.0, 4000.0));
    assert_eq!(edges(0, 1.0, 2.0), (1, 0.5, 0.5));
    assert_eq!(edges(16000, -5.0, f32::INFINITY), (16000, 0.0, 8000.0));
    assert_eq!(edges(16000, f32::NAN, f32::NAN), (16000, 0.0, 0.0));
    assert_eq!(edges(16000, 3000.0, 100.0), (16000, 3000.0, 3000.0));

    for offset in [-1.0, 0.0, f32::NAN] {
        let mfcc = KeywordSpottingMfcc::new(16000).with_log_offset(offset);

        assert_eq!(mfcc.log_offset(), f32::MIN_POSITIVE);
    }

    // Empty bands hold only the log offset.
    let empty = KeywordSpottingMfcc::new(16000).with_band_edges(3000.0, 3000.0);

    assert_eq!(empty.log_mel(&[0.3; 640]).unwrap(), [1e-6f32.ln(); 40]);
}

#[test]
fn invalid_samples_do_not_panic() {
    let mut mfcc = KeywordSpottingMfcc::new(16000);
    let mut audio = [0.5f32; 1280];

    audio[100] = f32::NAN;
    audio[900] = f32::INFINITY;

    // The frames at 0, 320 and 640 hold the NaN or the infinite sample.
    let results = feed(&mut mfcc, &audio);

    assert_eq!(results.len(), 3);
    assert!(results.iter().all(|row| !all_finite(row)));

    // A later frame that does not hold them is not affected.
    assert!(
        feed(&mut mfcc, &[0.5; 640])
            .iter()
            .all(|row| all_finite(row))
    );
}

#[test]
fn small_frames_and_odd_sizes_work() {
    // A frame of one sample has a window of 1.
    let mut tiny = Mfcc::<1, 256, 4, 4>::new(8000).with_hop(1);
    let mut count = 0;

    tiny.process(&[0.5, -0.5, 0.25], |coefficients| {
        assert!(all_finite(coefficients));
        count += 1;
    });

    assert_eq!(count, 3);
    assert!(all_finite(
        &Mfcc::<256, 256, 8, 8>::new(8000)
            .compute(&[0.1; 256])
            .unwrap()
    ));
    assert!(all_finite(
        &Mfcc::<5, 256, 3, 2>::new(8000).compute(&[0.1; 5]).unwrap()
    ));
}
