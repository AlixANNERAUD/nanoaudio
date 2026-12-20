# pitch-reference

Writes `crates/nanoaudio-analysis/tests/data/pitch.txt`, the reference of the `PitchDetector` tests. For each synthetic signal, the file holds its parameters and the pitch that `librosa.yin` finds in each block. The tests build the same signals from the same formula, so the file holds no samples.

It pins librosa 0.10.2.post1, the last version whose `yin` compares a fixed window, as `PitchDetector` does. From 0.11, `librosa.yin` compares the whole frame.

Run it from the repository root with [uv](https://docs.astral.sh/uv/):

```sh
uv run --project tools/pitch-reference python -I tools/pitch-reference/generate.py
```

The output is deterministic: run it again and commit the file when a signal or a setting changes.
