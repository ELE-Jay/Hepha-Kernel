"""Extract the archived int8 acoustic TFLite graph and replay inputs on leon."""

import argparse
from functools import reduce
import json
import math
from operator import mul
from pathlib import Path
import re
import struct

from stm32f4 import sha


class Flatbuffer:
    def __init__(self, data):
        if data[4:8] != b"TFL3":
            raise ValueError("Expected a TFLite version 3 model")
        self.data = data
        self.root = self.scalar(0)

    def scalar(self, addr, fmt="I"):
        return struct.unpack_from("<" + fmt, self.data, addr)[0]

    def field(self, addr, index):
        vtable = addr - self.scalar(addr, "i")
        entry = 4 + 2 * index
        offset = self.scalar(vtable + entry, "H") if entry < self.scalar(vtable, "H") else 0
        return addr + offset if offset else 0

    def value(self, table, index, fmt="I"):
        addr = self.field(table, index)
        return self.scalar(addr, fmt) if addr else 0

    def link(self, addr):
        return addr + self.scalar(addr) if addr else 0

    def vector(self, table, index, fmt="I"):
        addr = self.link(self.field(table, index))
        return struct.unpack_from("<" + str(self.scalar(addr)) + fmt, self.data, addr + 4) if addr else ()

    def tables(self, table, index):
        addr = self.link(self.field(table, index))
        return [self.link(addr + 4 + 4 * i) for i in range(self.scalar(addr))]


def q31(scale):
    fraction, shift = math.frexp(scale)
    multiplier = int(fraction * (1 << 31) + 0.5)
    if multiplier == 1 << 31:
        return multiplier // 2, shift + 1
    return multiplier, shift


def array(items):
    return "[" + ",".join(map(str, items)) + "]"


def prepare(model, header, output):
    graph = Flatbuffer(model.read_bytes())
    if graph.value(graph.root, 0) != 3:
        raise ValueError("Unsupported TFLite schema version")
    subgraph, = graph.tables(graph.root, 2)
    tensors = graph.tables(subgraph, 0)
    buffers = graph.tables(graph.root, 4)
    codes = [max(graph.value(t, 0, "b"), graph.value(t, 3)) for t in graph.tables(graph.root, 1)]
    operators = graph.tables(subgraph, 3)
    shapes = [(16,), (1, 28, 30, 16), (1, 3, 3, 16), (1, 30, 32, 1), (16,),
              (1, 12, 13, 16), (16, 3, 3, 16), (9,), (1, 9), (9, 576), (1, 3),
              (3,), (1, 3), (3, 9), (1, 14, 15, 16), (1, 6, 6, 16)]
    if [graph.vector(t, 0, "i") for t in tensors] != shapes:
        raise ValueError("Archived acoustic tensor shapes differ")
    plan = [(4, (3, 2, 0), (1,), (1, 1, 1, 16, 1)),
            (17, (1,), (14,), (1, 2, 2, 2, 2)),
            (3, (14, 6, 4), (5,), (1, 1, 1, 1)),
            (17, (5,), (15,), (1, 2, 2, 2, 2)),
            (9, (15, 9, 7), (8,), (1,)),
            (9, (8, 13, 11), (10,), (0,)),
            (25, (10,), (12,), (1.0,))]
    if len(operators) != len(plan) or graph.vector(subgraph, 1) != (3,) or graph.vector(subgraph, 2) != (12,):
        raise ValueError("Archived acoustic graph interface differs")
    for op, (code, ins, outs, values) in zip(operators, plan):
        options = graph.link(graph.field(op, 4))
        formats = {4: "biiib", 17: "biiii", 3: "biib", 9: "b", 25: "f"}
        actual = (codes[graph.value(op, 0)], graph.vector(op, 1, "i"), graph.vector(op, 2, "i"),
                  tuple(graph.value(options, i, fmt) for i, fmt in enumerate(formats[code])))
        if actual != (code, ins, outs, values):
            raise ValueError("Archived acoustic operator or settings differ")

    def quant(index):
        params = graph.link(graph.field(tensors[index], 4))
        return graph.vector(params, 2, "f"), graph.vector(params, 3, "q")

    def tensor(index, fmt):
        address = buffers[graph.value(tensors[index], 2)]
        raw = bytes(graph.vector(address, 0, "B"))
        return [item[0] for item in struct.iter_unpack("<" + fmt, raw)]

    declarations = []
    for (name, source, weights, bias, target, relu, channels) in (
        ("depthwise", 3, 2, 0, 1, True, 16), ("conv", 14, 6, 4, 5, True, 16),
        ("hidden", 15, 9, 7, 8, True, 9), ("logits", 8, 13, 11, 10, False, 3),
    ):
        (s,), (zi,) = quant(source)
        (t,), (zo,) = quant(target)
        scales, zw = quant(weights)
        if any(zw) or len(scales) not in (1, channels) or not (s > 0 and t > 0 and all(x > 0 for x in scales)):
            raise ValueError("Unsupported acoustic quantization")
        if len(scales) == 1:
            scales = scales * channels
        multipliers, shifts = zip(*(q31(s * w / t) for w in scales))
        wvalues, bvalues = tensor(weights, "b"), tensor(bias, "i")
        if len(wvalues) != reduce(mul, shapes[weights]) or len(bvalues) != channels:
            raise ValueError("Wrong acoustic weights or biases")
        declarations.append(f"{name}: Layer {{weights: &{array(wvalues)}, bias: &{array(bvalues)}, "
                            f"multiplier: &{array(multipliers)}, shift: &{array(shifts)}, "
                            f"zero_in: {zi}, zero_out: {zo}, minimum: {zo if relu else -128}}}")
    (logit_scale,), _ = quant(10)
    if quant(12) != ((1.0 / 256,), (-128,)):
        raise ValueError("Wrong acoustic softmax output quantization")
    exp = [int(math.exp(-logit_scale * delta) * (1 << 24) + 0.5) for delta in range(256)]
    declarations.append(f"softmax_weights: &{array(exp)}")
    text = header.read_text()
    match = re.search(r"acoustic_inputs\[\]\[960\] = \{(.*?)\n\};", text, re.S)
    if not match:
        raise ValueError("Missing archived acoustic input tensors")
    rows = [bytes(map(int, re.findall(r"\d+", row))) for row in re.findall(r"\{([^{}]+)\}", match[1])]
    if len(rows) != 4 or any(len(row) != 960 for row in rows):
        raise ValueError("Wrong archived acoustic input size")
    output.mkdir(parents=True, exist_ok=True)
    rust = output / "asc-network.rs"
    inputs = output / "asc-inputs.bin"
    rust.write_text("Network {\n    " + ",\n    ".join(declarations) + "\n}\n")
    inputs.write_bytes(b"".join(rows))
    (output / "asc-binding.json").write_text(json.dumps(dict(
        tflite=sha(model), inputs_header=sha(header), coefficients=sha(rust), inputs=sha(inputs),
    ), indent=2) + "\n")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--model", type=Path, required=True)
    cli.add_argument("--inputs", type=Path, required=True)
    cli.add_argument("--output", type=Path, required=True)
    args = cli.parse_args()
    prepare(args.model, args.inputs, args.output)
