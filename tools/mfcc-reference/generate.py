"""Writes the reference vectors of the MFCC tests of nanoaudio-analysis.

The vectors come from the functions of tf.signal that the training pipeline of
the MLPerf Tiny keyword spotting model calls. The input signals are 16-bit PCM,
as a recorded signal is. Run it with `uv run python -I generate.py`.
"""

import argparse
import os
from pathlib import Path

os.environ.setdefault("TF_CPP_MIN_LOG_LEVEL", "3")

import numpy as np  # noqa: E402
import tensorflow as tf  # noqa: E402

DEFAULT_OUTPUT = Path(__file__).resolve().parent / "../../crates/nanoaudio-analysis/tests/mfcc"

KEYWORD_SPOTTING = {
    "sample_rate": 16000,
    "frame_length": 640,
    "frame_step": 320,
    "fft_length": 1024,
    "mel_bands": 40,
    "lower_edge": 20.0,
    "upper_edge": 4000.0,
    "coefficients": 10,
    "log_offset": 1e-6,
}

# An odd frame length, a smaller transform and other bands, to cover the options.
TELEPHONE = {
    "sample_rate": 8000,
    "frame_length": 401,
    "frame_step": 160,
    "fft_length": 512,
    "mel_bands": 26,
    "lower_edge": 100.0,
    "upper_edge": 3800.0,
    "coefficients": 13,
    "log_offset": 1e-3,
}


def to_pcm(signal):
    return np.clip(np.round(signal * 32768.0), -32768, 32767).astype(np.int16)


def sine(count, rate, frequency, amplitude):
    time = np.arange(count) / rate
    return amplitude * np.sin(2.0 * np.pi * frequency * time)


def chirp(count, rate, start, stop, amplitude):
    time = np.arange(count) / rate
    duration = count / rate
    phase = 2.0 * np.pi * (start * time + (stop - start) * time * time / (2.0 * duration))
    return amplitude * np.sin(phase)


def noise(count, amplitude, seed):
    generator = np.random.RandomState(seed)
    return amplitude * generator.uniform(-1.0, 1.0, count)


def reference(pcm, parameters):
    audio = tf.constant(pcm.astype(np.float32) / 32768.0)
    stfts = tf.signal.stft(
        audio,
        frame_length=parameters["frame_length"],
        frame_step=parameters["frame_step"],
        fft_length=parameters["fft_length"],
        window_fn=tf.signal.hann_window,
    )
    spectrograms = tf.abs(stfts)
    weights = tf.signal.linear_to_mel_weight_matrix(
        parameters["mel_bands"],
        parameters["fft_length"] // 2 + 1,
        parameters["sample_rate"],
        parameters["lower_edge"],
        parameters["upper_edge"],
    )
    mel = tf.tensordot(spectrograms, weights, 1)
    log_mel = tf.math.log(mel + parameters["log_offset"])
    mfccs = tf.signal.mfccs_from_log_mel_spectrograms(log_mel)[..., : parameters["coefficients"]]

    return log_mel.numpy(), mfccs.numpy()


def write_case(directory, name, description, signal, parameters):
    pcm = to_pcm(signal)
    log_mel, mfccs = reference(pcm, parameters)
    lines = [f"# {description}", "[config]"]
    lines += [f"{key} {value!r}" for key, value in parameters.items()]
    lines += [f"[pcm {len(pcm)}]"]
    lines += [" ".join(map(str, pcm[start : start + 16])) for start in range(0, len(pcm), 16)]
    for section, matrix in [("log_mel", log_mel), ("mfcc", mfccs)]:
        lines += [f"[{section} {matrix.shape[0]} {matrix.shape[1]}]"]
        lines += [" ".join("%.9e" % value for value in row) for row in matrix]

    (directory / f"{name}.txt").write_text("\n".join(lines) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--output", type=Path, default=DEFAULT_OUTPUT)
    directory = parser.parse_args().output
    directory.mkdir(parents=True, exist_ok=True)

    rate = KEYWORD_SPOTTING["sample_rate"]
    short = 640 + 4 * 320  # Five frames.
    write_case(directory, "sine", "A 1234.5 Hz sine of amplitude 0.5.", sine(short, rate, 1234.5, 0.5), KEYWORD_SPOTTING)
    write_case(directory, "chirp", "A linear chirp from 100 Hz to 7900 Hz of amplitude 0.5.", chirp(short, rate, 100.0, 7900.0, 0.5), KEYWORD_SPOTTING)
    write_case(directory, "noise", "Uniform noise of amplitude 0.5, seed 1.", noise(short, 0.5, 1), KEYWORD_SPOTTING)
    write_case(directory, "quiet", "Uniform noise of amplitude 0.001, seed 2: the band energies are near the log offset.", noise(short, 0.001, 2), KEYWORD_SPOTTING)
    write_case(directory, "second", "One second, 49 frames: a chirp from 100 Hz to 3900 Hz over noise, seed 3.", 0.3 * chirp(rate, rate, 100.0, 3900.0, 1.0) + 0.02 * noise(rate, 1.0, 3), KEYWORD_SPOTTING)

    rate = TELEPHONE["sample_rate"]
    count = 401 + 9 * 160  # Ten frames.
    write_case(directory, "telephone", "A chirp from 200 Hz to 3500 Hz over noise, with an odd frame length.", 0.4 * chirp(count, rate, 200.0, 3500.0, 1.0) + 0.01 * noise(count, 1.0, 4), TELEPHONE)


if __name__ == "__main__":
    main()
