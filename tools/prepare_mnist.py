"""Convert the pinned NNoM benchmark fixture to Rust-readable tensors on leon."""

import argparse
import json
import re
from pathlib import Path

from stm32f4 import sha

LAYERS = (("CONV2D_1", 12, 9), ("CONV2D_2", 24, 108), ("CONV2D_3", 48, 216),
          ("DENSE_1", 96, 768), ("DENSE_2", 10, 96))


def vector(text, name, count):
    match = re.search(r"(?m)^#define\s+" + re.escape(name) + r"\s+\{([^}]+)\}", text)
    if not match:
        raise ValueError(f"Missing pinned tensor {name}")
    values = [int(value) for value in match[1].split(",") if value.strip()]
    if len(values) != count or any(not -128 <= value <= 127 for value in values):
        raise ValueError(f"Invalid tensor values or shape for {name}")
    return bytes(value & 255 for value in values)


def row_major(values, rows, cols):
    if cols % 4 != 0:
        raise ValueError("The two pinned dense matrices have four-column blocks")
    result = bytearray(len(values))
    full_rows = rows // 4 * 4
    cursor = 0
    # NNoM exports groups of four rows for the Q7 optimized dense kernel.
    for row in range(0, full_rows, 4):
        for col in range(0, cols, 4):
            for dy, dx in ((0, 0), (1, 0), (0, 2), (1, 2), (2, 0), (3, 0), (2, 2), (3, 2),
                           (0, 1), (1, 1), (0, 3), (1, 3), (2, 1), (3, 1), (2, 3), (3, 3)):
                result[(row + dy) * cols + col + dx] = values[cursor]
                cursor += 1
    result[full_rows * cols:] = values[cursor:]
    return result


def prepare(weights, images, output):
    original = weights.read_text()
    corpus = images.read_text()
    if not all(part in original for part in (
        "Input(shape(28, 28, 1)", "Conv2D(12,", "Conv2D(24,", "Conv2D(48,",
        "Dense(96,", "Dense(10,", "Softmax()", "PADDING_SAME",
    )):
        raise ValueError("The pinned graph topology differs")
    contents = bytearray()
    for name, out_channels, width in LAYERS:
        coefficients = vector(original, name + "_KERNEL_0", out_channels * width)
        if name.startswith("DENSE"):
            coefficients = row_major(coefficients, out_channels, width)
        contents.extend(coefficients)
        contents.extend(vector(original, name + "_BIAS_0", out_channels))
    pixels = b"".join(vector(corpus, f"IMG{index}", 784) for index in range(10))
    output.mkdir(parents=True, exist_ok=True)
    weights_bin = output / "mnist-weights.bin"
    images_bin = output / "mnist-images.bin"
    weights_bin.write_bytes(contents)
    images_bin.write_bytes(pixels)
    (output / "mnist-binding.json").write_text(json.dumps(dict(
        weights_header=sha(weights), images_header=sha(images),
        weights=sha(weights_bin), images=sha(images_bin),
    ), indent=2) + "\n")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--weights", type=Path, required=True)
    cli.add_argument("--images", type=Path, required=True)
    cli.add_argument("--output", type=Path, required=True)
    args = cli.parse_args()
    prepare(args.weights, args.images, args.output)
