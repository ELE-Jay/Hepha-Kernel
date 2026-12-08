"""Prepare frozen labelled FSDD tensors and a two-exit integer model on leon."""

import argparse
from pathlib import Path
import tarfile
import wave
import struct

import numpy as np

from stm32f4 import freeze, require, sha

SCALE = 32
FFT = 256
FEATURES = 64
LAYERS = [(FEATURES, 24), (24, 24), (24, 2), (24, 2)]
EDGES = [1, 2, 3, 5, 7, 9, 12, 15, 20, 26, 33, 42, 53, 67, 85, 106, 129]


def extract(path):
    with wave.open(str(path), "rb") as audio:
        require((audio.getframerate(), audio.getnchannels(), audio.getsampwidth()) == (8000, 1, 2),
                "Unexpected FSDD WAV format")
        data = np.frombuffer(audio.readframes(audio.getnframes()), dtype="<i2").astype(float)
    data /= max(np.abs(data).max(), 1)
    if len(data) < FFT*2:
        data = np.pad(data, (0, FFT*2-len(data)), "constant")
    frames = np.stack([data[i:i+FFT] for i in range(0, len(data)-FFT+1, FFT//4)])
    spec = np.abs(np.fft.rfft(frames*np.hanning(FFT), axis=1))**2
    bands = np.stack([spec[:, lo:hi].mean(axis=1) for lo, hi in zip(EDGES, EDGES[1:])], axis=1)
    f = np.stack([p.mean(axis=0) for p in np.array_split(bands, 4)]) .reshape(FEATURES)
    f = np.log(np.maximum(f/f.max(), 1e-5))
    return np.rint((1 + f/12)*SCALE).clip(0, SCALE).astype(np.int8)


def train(x, labels):
    rng = np.random.RandomState(824)
    weights = [rng.normal(0, np.sqrt(2/n), size=(n, m)) for n,m in LAYERS]
    bias = [np.zeros(m) for _,m in LAYERS]
    params = weights + bias
    moments = [np.zeros_like(p) for p in params]
    variance = [np.zeros_like(p) for p in params]
    target = np.eye(2)[labels]
    x = x.astype(float)/SCALE
    for step in range(1, 401):
        a = np.clip(x @ weights[0] + bias[0], 0, 3.9)
        b = np.clip(a @ weights[1] + bias[1], 0, 3.9)
        ea, eb = a @ weights[2] + bias[2], b @ weights[3] + bias[3]
        for score in (ea, eb):
            score -= score.max(axis=1, keepdims=True)
            np.exp(score, out=score)
            score /= score.sum(axis=1, keepdims=True)
            score -= target
            score /= len(x)
        gb = (eb @ weights[3].T) * ((0 < b) & (b < 3.9))
        ga = (ea @ weights[2].T + gb @ weights[1].T) * ((0 < a) & (a < 3.9))
        gradients = [x.T @ ga, a.T @ gb, a.T @ ea, b.T @ eb,
                     ga.sum(0), gb.sum(0), ea.sum(0), eb.sum(0)]
        for p, m, v, g in zip(params, moments, variance, gradients):
            g += 1e-4*p
            m[:] = .9*m + .1*g
            v[:] = .999*v + .001*g*g
            p -= .015*(m/(1-.9**step))/(np.sqrt(v/(1-.999**step)) + 1e-8)
    return weights, bias


def quantize(weights, bias):
    for w, b in zip(weights, bias):
        shift = min(12, max(0, int(np.floor(np.log2(127/np.abs(w).max())))))
        yield shift, np.rint(w*(1<<shift)).astype(np.int8), np.rint(b*SCALE*(1<<shift)).astype("<i4")


def run_int(x, layers):
    def matrix(a, index):
        _, w, b = layers[index]
        return a.astype(np.int32) @ w.astype(np.int32) + b
    a = (matrix(x, 0) >> layers[0][0]).clip(0, 127)
    b = (matrix(a, 1) >> layers[1][0]).clip(0, 127)
    return matrix(a, 2), matrix(b, 3)


def records(logits):
    raw = logits.astype("<i4").view(np.uint8).reshape(len(logits), 8)
    digest = np.full(len(logits), 2166136261, dtype=np.uint32)
    for column in raw.T:
        digest = (digest ^ column)*np.uint32(16777619)
    return np.argmax(logits, axis=1), np.abs(logits[:, 0] - logits[:, 1]), digest


def arm_view(early, full, labels, threshold):
    pick = early[1] >= threshold
    votes = np.where(pick, early[0], full[0])
    return dict(cases=len(labels), full_correct=int((full[0] == labels).sum()),
                early=int(pick.sum()), early_correct=int(((early[0] == labels) & pick).sum()),
                gated_correct=int((votes == labels).sum()))


def prepare(args):
    paths = sorted(p for p in args.recordings.glob("*.wav") if int(p.name.split("_")[0]) < 2)
    require(len(paths) == 600, "FSDD subset differs")
    labels = np.array([int(p.name.split("_")[0]) for p in paths])
    index = np.array([int(p.stem.split("_")[-1]) for p in paths])
    test, train_set, calibrate = index < 5, (index >= 5) & (index < 35), index >= 35
    args.output.mkdir()
    freeze(args.output / "split.json", dict(upstream="FSDD v1.0.10", ref="d6938f9",
             archive_sha256=sha(args.archive), split={"train": [5, 34], "calibration": [35, 49], "test": [0, 4]},
             recordings=[dict(file=p.name, sha256=sha(p)) for p in paths]))
    with tarfile.open(str(args.output/"selected-recordings.tar.gz"), "w:gz") as archive:
        for p in paths:
            archive.add(str(p), arcname=p.name)
    features = np.stack([extract(p) for p in paths])
    layers = list(quantize(*train(features[train_set], labels[train_set])))
    parameters = b"".join(bytes([shift]) + w.T.tobytes() + b.tobytes() for shift,w,b in layers)
    (args.output/"speech-parameters.bin").write_bytes(parameters)
    early, full = map(records, run_int(features[calibrate], layers))
    threshold = None
    for candidate in np.unique(early[1]):
        out = arm_view(early, full, labels[calibrate], int(candidate))
        if out["early"] >= 20 and 100*out["early_correct"] >= 99*out["early"] and out["gated_correct"] >= out["full_correct"]:
            threshold = int(candidate)
            break
    require(threshold is not None, "No acoustic calibration threshold meets the frozen quality rule")
    freeze(args.output/"calibration.json", dict(margin=threshold, results=arm_view(early, full, labels[calibrate], threshold)))
    offsets = np.flatnonzero(test)
    offsets = offsets[np.random.RandomState(825).permutation(len(offsets))]
    test_early, test_full = map(records, run_int(features[offsets], layers))
    labels_test = labels[offsets]
    (args.output/"speech-inputs.bin").write_bytes(features[offsets[:24]].tobytes())
    (args.output/"speech-margin.bin").write_bytes(struct.pack("<I", threshold))
    freeze(args.output/"oracle.json", dict(margin=threshold,
           results=arm_view(test_early, test_full, labels_test, threshold),
           records=[dict(file=paths[offset].name, label=int(labels_test[i]),
                         early=[int(a[i]) for a in (test_early[0], test_early[2], test_early[1])],
                         full=[int(a[i]) for a in (test_full[0], test_full[2], test_full[1])],
                         eligible=bool(test_early[1][i] >= threshold)) for i,offset in enumerate(offsets)]))
    freeze(args.output/"assets.json", {p.name: sha(p) for p in sorted(args.output.iterdir())})
    print(arm_view(test_early, test_full, labels_test, threshold))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    for name in ("recordings", "archive", "output"):
        cli.add_argument("--"+name, type=Path, required=True)
    prepare(cli.parse_args())
