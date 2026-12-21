"""Writes the librosa.yin reference of the PitchDetector tests.

Each line of the output names a synthetic signal, its settings, and the pitch that
librosa.yin finds in each block. The Rust tests build the same signal from the same
formula, so the output holds no samples.
"""

import math
import pathlib

import librosa
import numpy as np

FRAME = 1024
LENGTH = 8000
OUTPUT = (
    pathlib.Path(__file__).resolve().parents[2]
    / "crates/nanoaudio-analysis/tests/data/pitch.txt"
)
MASK = (1 << 64) - 1

GUITAR = (60.0, 1400.0, 0.1)
VOICE = (60.0, 1000.0, 0.15)


def case(name, rate, settings, tones, noise=0.0, hop=512):
    return {
        "name": name,
        "rate": rate,
        "settings": settings,
        "tones": tones,
        "noise": noise,
        "hop": hop,
    }


CASES = [
    *(
        case(f"sine-{frequency:g}", 16000, GUITAR, [(frequency, 0.5)])
        for frequency in [65.0, 82.41, 110.0, 146.83, 196.0, 246.94, 329.63, 440.0]
    ),
    *(
        case(f"sine-{frequency:g}", 16000, GUITAR, [(frequency, 0.5)], hop=256)
        for frequency in [659.26, 880.0, 1318.51]
    ),
    *(
        case(f"sine-{frequency:g}-44100", 44100, (90.0, 1400.0, 0.1), [(frequency, 0.5)])
        for frequency in [110.0, 440.0, 1000.0]
    ),
    case("weak-fundamental-150", 16000, VOICE, [(150.0, 0.1), (300.0, 0.5), (450.0, 0.3)]),
    case(
        "weak-fundamental-98",
        16000,
        GUITAR,
        [(98.0, 0.05), (196.0, 0.4), (294.0, 0.3), (392.0, 0.2)],
    ),
    case("harmonics-120", 16000, VOICE, [(120.0 * k, 0.3 / k) for k in range(1, 9)]),
    case("noisy-330", 16000, VOICE, [(330.0, 0.4)], noise=0.1),
]


def signal(rate, tones, noise):
    """Returns the samples, as the Rust tests compute them."""
    state = 1
    samples = []

    for index in range(LENGTH):
        value = 0.0

        for frequency, amplitude in tones:
            value += amplitude * math.sin(2.0 * math.pi * frequency * index / rate)

        state ^= (state << 13) & MASK
        state ^= state >> 7
        state ^= (state << 17) & MASK
        value += noise * (2.0 * ((state >> 11) / float(1 << 53)) - 1.0)
        samples.append(max(-32768, min(32767, math.floor(value * 32767.0 + 0.5))))

    return samples


def main():
    lines = []

    for entry in CASES:
        minimum, maximum, threshold = entry["settings"]
        samples = np.array(signal(entry["rate"], entry["tones"], entry["noise"])) / 32768.0
        # librosa compares the window that starts on the second sample of each frame,
        # and the PitchDetector the one that starts on the first: one leading sample
        # aligns them.
        shifted = np.concatenate(([0.0], samples))
        pitch = librosa.yin(
            shifted,
            fmin=minimum,
            fmax=maximum,
            sr=entry["rate"],
            frame_length=FRAME,
            hop_length=entry["hop"],
            trough_threshold=threshold,
            center=False,
        )[: (LENGTH - FRAME) // entry["hop"] + 1]
        tones = ",".join(f"{frequency!r}:{amplitude!r}" for frequency, amplitude in entry["tones"])
        lines.append(
            " ".join(
                [
                    entry["name"],
                    f"rate={entry['rate']}",
                    f"hop={entry['hop']}",
                    f"minimum={minimum!r}",
                    f"maximum={maximum!r}",
                    f"threshold={threshold!r}",
                    f"noise={entry['noise']!r}",
                    f"tones={tones}",
                    "librosa=" + ",".join(f"{value:.6f}" for value in pitch),
                ]
            )
        )

    OUTPUT.write_text(
        f"# librosa {librosa.__version__}, frame {FRAME}, {LENGTH} samples:"
        " tools/pitch-reference/generate.py\n" + "\n".join(lines) + "\n"
    )


if __name__ == "__main__":
    main()
