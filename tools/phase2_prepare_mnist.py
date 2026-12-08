"""Fit and freeze the auxiliary int8 classifier using leon-local MNIST."""

import argparse
import gzip
from pathlib import Path
import shutil
import struct
import subprocess

import numpy as np

from stm32f4 import freeze, read, require, sha

PIXELS = 784
FEATURES = 588
CLASSES = 10
TRAIN, CALIBRATION, TEST, BOARD = 6000, 1200, 1200, 24
SEED = 40732
IDX_FILES = {
    "train-images-idx3-ubyte.gz": "f68b3c2dcbeaaa9fbdd348bbdeb94873",
    "train-labels-idx1-ubyte.gz": "d53e105ee54ea40749a09fcbcd1e9432",
    "t10k-images-idx3-ubyte.gz": "9fb629c4189551a2d022fa330f9573f3",
    "t10k-labels-idx1-ubyte.gz": "ec29112dd5afa0611ce80d1b7f02629c",
}


def dataset(root, partition):
    images = gzip.decompress((root / (partition + "-images-idx3-ubyte.gz")).read_bytes())
    labels = gzip.decompress((root / (partition + "-labels-idx1-ubyte.gz")).read_bytes())
    tag, n, rows, cols = struct.unpack_from(">4I", images)
    require((tag, rows, cols) == (2051, 28, 28) and len(images) == 16 + n*PIXELS
            and struct.unpack_from(">2I", labels) == (2049, n) and len(labels) == n + 8,
            "MNIST IDX format or images/labels differ")
    return (np.frombuffer(images, dtype=np.uint8, offset=16).reshape(n, PIXELS),
            np.frombuffer(labels, dtype=np.uint8, offset=8))


def features(args, name, images, classify=False):
    # Pixel*127/255 has no halfway cases for integer pixels.
    q7 = ((images.astype(np.uint16)*127 + 127)//255).astype(np.uint8)
    path = args.work / (name + ".q7")
    path.write_bytes(q7.tobytes())
    activations = args.work / (name + ".features")
    cmd = [str(args.oracle), str(args.weights), str(path), str(activations)]
    full = args.work / (name + ".predictions")
    if classify:
        cmd.append(str(full))
    subprocess.run(cmd, check=True)
    x = np.fromfile(str(activations), dtype=np.int8).reshape(len(images), FEATURES)
    predictions = np.fromfile(str(full), dtype="<u4").reshape(len(images), 3) if classify else None
    return q7, x, predictions


def fit_head(features, labels):
    # The intercept is unregularized. The scale is fixed jointly across logits.
    x = features.astype(np.float64)/127
    y = np.eye(CLASSES, dtype=np.float64)[labels]
    mx, my = x.mean(axis=0), y.mean(axis=0)
    x -= mx
    normal = x.T @ x
    normal.flat[::FEATURES + 1] += 4
    weights = np.linalg.solve(normal, x.T @ (y - my))
    bias = my - mx @ weights
    scale = 127 / np.abs(weights).max()
    return np.rint(weights.T * scale).astype(np.int8), np.rint(bias * scale * 127).astype("<i4")


def evaluate(x, matrix, bias, labels, full):
    logits = x.astype(np.int32) @ matrix.T.astype(np.int32) + bias
    early = np.argmax(logits, axis=1)
    best_two = np.sort(logits, axis=1)[:, -2:]
    margin = best_two[:, 1] - best_two[:, 0]
    digest = np.full(len(x), 2166136261, dtype=np.uint32)
    raw = logits.astype("<i4").view(np.uint8).reshape(len(x), CLASSES*4)
    for column in raw.T:
        digest = (digest ^ column) * np.uint32(16777619)
    return logits, early, margin, digest, early == labels, full[:, 0] == labels


def summary(threshold, measured):
    _, _, margins, _, correct, full_correct = measured
    use_early = margins >= threshold
    return dict(examples=len(margins), full_correct=int(full_correct.sum()),
                early_accepted=int(use_early.sum()),
                early_accepted_correct=int((use_early & correct).sum()),
                quality_gated_correct=int(np.where(use_early, correct, full_correct).sum()))


def calibration_pass(result, confirm):
    accepted = result["early_accepted"]
    correct = result["early_accepted_correct"]
    lost = result["full_correct"] - result["quality_gated_correct"]
    if confirm:
        return accepted >= 30 and 200*correct >= 199*accepted and 200*lost <= CALIBRATION
    return accepted >= 30 and 100*correct >= 98*accepted and 100*lost <= CALIBRATION


def run(args):
    import hashlib

    for file, digest in IDX_FILES.items():
        require(hashlib.md5((args.data / file).read_bytes()).hexdigest() == digest, file + " differs")
    args.work.mkdir()
    args.output.mkdir()
    train_x, train_y = dataset(args.data, "train")
    test_x, test_y = dataset(args.data, "t10k")
    rng = np.random.RandomState(SEED)
    order = rng.permutation(len(train_y))
    train, calib = order[:TRAIN], order[TRAIN:TRAIN+CALIBRATION]
    confirm = args.confirmation_of is not None
    test_offset = TEST if confirm else 0
    test = rng.permutation(len(test_y))[test_offset:test_offset+TEST]
    previous = {}
    if confirm:
        prior = read(args.confirmation_of / "split.json")
        require(train.tolist() == prior["train"] and calib.tolist() == prior["calibration"]
                and not set(test.tolist()) & set(prior["test"]), "The confirmation inputs overlap")
        previous = {"parent_split_sha256": sha(args.confirmation_of / "split.json"),
                    "parent_oracle_sha256": sha(args.confirmation_of / "oracle.json")}
    freeze(args.output / "split.json", dict(seed=SEED, source={
        name: sha(args.data / name) for name in IDX_FILES}, train=train.tolist(),
        calibration=calib.tolist(), test=test.tolist(), board=test[:BOARD].tolist(),
        trunk_sha256=sha(args.weights), **previous))

    selected = {}
    cq, cx, cf = features(args, "calibration", train_x[calib], classify=True)
    weights = args.output / "mnist-exit-head.bin"
    if confirm:
        prior_head = args.confirmation_of / weights.name
        require(sha(prior_head) == read(args.confirmation_of / "calibration.json")["head_sha256"],
                "The frozen exit coefficients differ")
        shutil.copyfile(prior_head, weights)
        matrix = np.fromfile(str(weights), dtype=np.int8, count=CLASSES*FEATURES).reshape(CLASSES, FEATURES)
        bias = np.frombuffer(weights.read_bytes()[CLASSES*FEATURES:], dtype="<i4")
    else:
        tq, tx, _ = features(args, "train", train_x[train])
        selected.update(train=tq, train_y=train_y[train])
        matrix, bias = fit_head(tx, train_y[train])
        weights.write_bytes(matrix.tobytes() + bias.tobytes())
    measured = evaluate(cx, matrix, bias, train_y[calib], cf)
    gate = None
    for candidate in np.unique(measured[2]):
        outcome = summary(int(candidate), measured)
        if calibration_pass(outcome, confirm):
            gate = int(candidate)
            break
    require(gate is not None, "No calibrated margin meets the preregistered quality requirement")
    freeze(args.output / "calibration.json", dict(margin=gate, head_sha256=sha(weights), confirmation=confirm,
                                                 results=summary(gate, measured)))
    # Test predictions are computed after the gate receipt has been written.
    vq, vx, vf = features(args, "test", test_x[test], classify=True)
    result = evaluate(vx, matrix, bias, test_y[test], vf)
    _, label, margin, digest, _, _ = result
    np.savez_compressed(str(args.output / "selected-inputs.npz"),
                        calibration=cq, calibration_y=train_y[calib], test=vq, test_y=test_y[test], **selected)
    (args.output / "phase2-images.bin").write_bytes(vq[:BOARD].tobytes())
    (args.output / "phase2-margin.bin").write_bytes(struct.pack("<I", gate))
    shutil.copyfile(args.weights, args.output / "mnist-weights.bin")
    expected = [dict(dataset_index=int(test[i]), label=int(test_y[test[i]]),
                     early=[int(label[i]), int(digest[i]), int(margin[i])],
                     full=vf[i].tolist(), eligible=bool(margin[i] >= gate))
                for i in range(TEST)]
    freeze(args.output / "oracle.json", dict(margin=gate, board_count=BOARD, records=expected,
                                             results=summary(gate, result)))
    freeze(args.output / "assets.json", {p.name: sha(p) for p in sorted(args.output.iterdir())})
    print("Calibration", summary(gate, measured))
    print("Test", summary(gate, result))
    print("Board", summary(gate, [column[:BOARD] for column in result]))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    for flag in ("data", "oracle", "weights", "output", "work"):
        cli.add_argument("--" + flag, required=True, type=Path)
    cli.add_argument("--confirmation-of", type=Path)
    run(cli.parse_args())
