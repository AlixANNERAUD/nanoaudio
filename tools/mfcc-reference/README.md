# mfcc-reference

Writes the reference vectors of the MFCC tests of `nanoaudio-analysis`, with the functions of `tf.signal` that the training pipeline of the MLPerf Tiny keyword spotting model calls. The TensorFlow Lite Micro audio front end is not a reference: it computes other features.

`generate.py` writes one text file for each case in `crates/nanoaudio-analysis/tests/mfcc/`: the configuration, the 16-bit PCM input, and the log-mel spectrum and the MFCC of every frame, with 10 significant digits. To regenerate them, install `uv` and run `uv run python -I generate.py` in this directory. The last digits depend on the version of TensorFlow and on the processor. The tests state their tolerance.
