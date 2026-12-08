"""Verify Rust execution of the archived visual and acoustic fixtures on STM32F407."""

import argparse
import json
from pathlib import Path
import signal
import struct

from capture import interrupted, sram_symbol
from stm32f4 import (
    DEFAULT_LOCK, FLASH, board_session, freeze, openocd, program, read, require, sha, tclpath, uid_guard,
)

CLOCK_HZ = 84_000_000
HEADER = struct.Struct("<8I")
RECORD = struct.Struct("<8I")
COUNTS = {"mnist": 40, "asc": 4}


def oracle(root):
    rows = {}
    binding = {}
    for name, count in COUNTS.items():
        path = root / f"{name}-oracle.txt"
        binding[name] = sha(path)
        source = [tuple(map(int, line.split())) for line in path.read_text().splitlines()]
        require(len(source) == count and [row[0] for row in source] == list(range(count)),
                f"Missing archived {name} oracle cases")
        rows[name] = [(row[2 if name == "mnist" else 1], row[3], row[4]) for row in source]
    return rows, binding


def decode(path, expected):
    raw = path.read_bytes()
    magic, status, clock, count, mnist, asc, fault, _ = HEADER.unpack_from(raw)
    require(magic == 0x544d4c31 and status == 0x444f4e45 and clock == CLOCK_HZ
            and (mnist, asc) == (40, 4) and count == mnist + asc,
            f"Unfinished TinyML witness, status={status:#x}, fault={fault:#x}, records={count}")
    rows = []
    for name, expected_rows in expected.items():
        for index, gold in enumerate(expected_rows):
            label, digest, margin, start, end, tx, dma, tc = RECORD.unpack_from(
                raw, HEADER.size + len(rows) * RECORD.size)
            require((label, digest, margin) == gold, f"{name} case {index} differs from the archived engine")
            require(0 < start < end <= tx < dma < tc and tc - tx >= 670 * 84,
                    f"Invalid {name} compute or DMA timestamps")
            rows.append(dict(model=name, case=index, label=label, digest=digest, margin=margin,
                             start=start, end=end, send=tx, dma=dma, wire_complete=tc))
    earlier = sorted(rows, key=lambda row: row["send"])
    require(all(a["wire_complete"] <= b["send"] for a, b in zip(earlier, earlier[1:])),
            "Overlapping physical UART frames")
    require(any(visual["start"] < a["start"] < visual["end"]
                or a["start"] < visual["start"] < a["end"]
                or (visual["start"] < a["wire_complete"] and a["send"] < visual["end"])
                for a in rows[mnist:] for visual in rows[:mnist]),
            "Both model streams were required to execute in the same workload")
    return rows


def run(args):
    expected, oracles = oracle(args.oracles)
    image = args.build / "workload.bin"
    addr, size, _ = sram_symbol(args.build, ("HEPHA_TINYML_WITNESS",))
    require(size == HEADER.size + RECORD.size * sum(COUNTS.values()), "Wrong TinyML witness size")
    inputs = {name: sha(args.build / name) for name in ("mnist-binding.json", "asc-binding.json")}
    common = dict(firmware_sha256=sha(image), elf_sha256=sha(args.build / "workload.elf"),
                  witness=[addr, size], oracle_sha256=oracles, input_binding_sha256=inputs)
    if not args.replay:
        chip = read(args.board_reference)
        plan = dict(common, uid=chip["uid"], original_flash=chip["original_flash"],
                    resets=args.resets, delay_ms=12000)
        args.output.mkdir(parents=True, exist_ok=False)
        freeze(args.output / "protocol.json", plan)
        signal.signal(signal.SIGTERM, interrupted)
        guard = uid_guard(plan["uid"])
        with board_session(args.output, plan["original_flash"], plan["uid"], args.lock):
            program(image, args.output / "program.log", plan["uid"])
            for reset in range(1, args.resets + 1):
                raw = args.output / f"reset-{reset}.bin"
                command = ("reset halt; " + guard
                           + f"verify_image {tclpath(image)} {FLASH:#x} bin; "
                           + f"resume; sleep {plan['delay_ms']}; halt; "
                           + f"dump_image {tclpath(raw)} {addr:#x} {size}")
                openocd(args.output / f"reset-{reset}.log", command)
                freeze(raw.with_suffix(".json"), dict(reset=reset, sha256=sha(raw)))
                decode(raw, expected)
    plan = read(args.output / "protocol.json")
    require(all(plan.get(key) == value for key, value in common.items()), "Build or oracle binding differs")
    proof = next(args.output.glob("connection-*/restored.json"))
    require(read(proof)["flash_sha256"] == plan["original_flash"], "Missing STM32 restoration evidence")
    rows = []
    for reset in range(1, plan["resets"] + 1):
        raw = args.output / f"reset-{reset}.bin"
        require(sha(raw) == read(raw.with_suffix(".json"))["sha256"], "TinyML witness digest differs")
        rows.extend(dict(row, reset=reset) for row in decode(raw, expected))
    summary = dict(resets=plan["resets"], model_cases_per_reset=COUNTS, correct=len(rows),
                   dma_completions=len(rows))
    freeze(args.output / "verified.json", dict(summary=summary, records=rows))
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--build", type=Path, required=True)
    cli.add_argument("--oracles", type=Path, required=True)
    cli.add_argument("--output", type=Path, required=True)
    cli.add_argument("--board-reference", type=Path)
    cli.add_argument("--lock", type=Path, default=DEFAULT_LOCK)
    cli.add_argument("--resets", type=int, default=3, choices=range(1, 4))
    cli.add_argument("--replay", action="store_true")
    args = cli.parse_args()
    if not args.replay and not args.board_reference:
        cli.error("capture requires the board reference")
    run(args)
