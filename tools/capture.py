"""Capture or replay the Hepha Kernel workload on STM32F407."""

import argparse
import json
from pathlib import Path
import signal
from statistics import median
import struct
from stm32f4 import (
    DEFAULT_LOCK, FLASH, board_session, freeze, openocd, program, read,
    record_reference, require, sha, tclpath, uid_guard,
)

WITNESS_HEADER = struct.Struct("<8I")
RECORD = struct.Struct("<11I")
MELDRT_RECORD = struct.Struct("<14I")
SEEDS = tuple(range(1, 9))
MODES = ("native-fixed", "native-checkpoint", "wamr-fixed", "wamr-checkpoint")
MELDRT_MODES = ("native-fixed", "native-meldrt", "wasm-fixed", "wasm-meldrt")
CLOCK_HZ = 84_000_000
MASK32 = (1 << 32) - 1
WITNESS_VERSIONS = {"MELDRT_WITNESS": 1, "HEPHA_WITNESS": 2,
                    "HEPHA_KERNEL_WITNESS": 3, "HEPHA_EXECUTION_WITNESS": 4,
                    "HEPHA_MELDRT_WITNESS": 5}
WITNESS_MAGIC = {1: 0x4d525431, 2: 0x48455032, 3: 0x48455033, 4: 0x48455034, 5: 0x48455035}
ISOLATION_MASK = {1: 0xff, 2: 0xfff, 3: 0xfff, 4: 0xfff, 5: 0xfff}
KERNEL_MASK = {1: 0, 2: 3, 3: 0x1f, 4: 0x1f, 5: 0xff}


def classify(seed):
    features = []
    for _ in range(16):
        seed = (seed ^ (seed << 13)) & MASK32
        seed ^= seed >> 17
        seed = (seed ^ (seed << 5)) & MASK32
        features.append((seed & 127) - 64)
    hidden = [max(0, h * 3 - 7 + sum(
        x * ((h * 13 + i * 7 + h * i * 3) % 17 - 8)
        for i, x in enumerate(features))) for h in range(8)]
    score = 11 + sum(x * ((h * 9 + 2) % 13 - 6) for h, x in enumerate(hidden))
    return abs(score) | ((1 << 31) if score < 0 else 0)


def refine(seed):
    digest = 0
    for i in range(1, 65):
        digest ^= classify(seed ^ ((i * 0x9e3779b9) & MASK32))
        digest = (digest * 16777619) & MASK32
    return digest


def witness_symbol(build):
    for line in (build / "symbols.txt").read_text().splitlines():
        values = line.split()
        if len(values) == 4 and values[3] in WITNESS_VERSIONS:
            addr, size = (int(value, 16) for value in values[:2])
            require(0x20000000 <= addr < addr + size <= 0x20020000, "Witness outside SRAM")
            return addr, size, WITNESS_VERSIONS[values[3]]
    raise ValueError("Missing firmware witness")


def checkpoint_evidence(mode, follow_up, inference, checkpoint, values):
    remaining, peer_due, report_due = values
    if mode % 2 == 0 or not follow_up:
        require(values == (0, 0, 0), "Unexpected MeldRT input in a fixed or short job")
        return False, {}
    expected = (1000, 6000) if mode < 2 else (10000, 1500000)
    expected_remaining = ((checkpoint - inference + 83) // 84) * 64
    require((peer_due, report_due) == expected and remaining == expected_remaining,
            "MeldRT deadline or continuation estimate differs")
    now = checkpoint // 84
    peer_first = now + 800
    report_first = now + remaining + 800
    selected = remaining > 0 and peer_first <= peer_due < report_first <= report_due
    return selected, dict(estimated_continuation_us=remaining,
                          peer_deadline_us=peer_due, report_deadline_us=report_due)


def decode(raw, modes, version):
    wire = MELDRT_RECORD if version >= 4 else RECORD
    names = MELDRT_MODES if version >= 4 else MODES
    require(modes in (2, 4) and len(raw) == WITNESS_HEADER.size + wire.size * len(SEEDS) * modes,
            "Invalid witness length or mode count")
    magic, state, frequency, observed_modes, count, isolation, fault, kernel = (
        WITNESS_HEADER.unpack_from(raw))
    require(magic == WITNESS_MAGIC[version] and state == 0x444f4e45,
            "Incomplete firmware witness (status={:#010x}, fault={:#010x}, "
            "completed={}, isolation={:#04x}, kernel={:#04x})".format(
                state, fault, count, isolation, kernel))
    require(frequency == CLOCK_HZ and observed_modes == modes
            and isolation == (ISOLATION_MASK[version] if modes == 4 else 0)
            and kernel == KERNEL_MASK[version],
            "Clock, runtime variant, or control result differs")
    require(count == len(SEEDS) * modes, "Missing task records")
    results = []
    for round_id, record in enumerate(wire.iter_unpack(raw[WITNESS_HEADER.size:])):
        mode, seed, handoff, start, inference, checkpoint, end, tx, tc, first, tail = record[:11]
        require((mode, seed) == (round_id // len(SEEDS), SEEDS[round_id % len(SEEDS)]),
                "Unexpected task identity")
        expected = classify(seed)
        follow_up = expected & 0x7fffffff < 2000
        require(first == expected and tail == (refine(seed) if follow_up else 0),
                "Prediction differs from the independent integer oracle")
        require(0 < inference < checkpoint < end and 0 < tx < tc,
                "Invalid inference or UART timestamps")
        # 8 bytes, each with a start and stop bit, at 115200 bps.
        require((tc - tx) * 1_000_000 >= 670 * CLOCK_HZ,
                "USART service finished before wire transmission")
        selected = mode % 2 == 1 and follow_up
        evidence = {}
        if version >= 4:
            selected, evidence = checkpoint_evidence(mode, follow_up, inference, checkpoint, record[11:])
        require(handoff == int(selected), "Unexpected dispatch decision")
        if handoff:
            require(checkpoint <= tx < tc < end, "Sender was not dispatched at inference checkpoint")
        else:
            require(end <= tx, "Native priority or no-follow-up control differs")
        results.append(dict(mode=names[mode], seed=seed, follow_up=follow_up, handoff=bool(handoff),
                            release_cycle=start, inference_cycle=inference,
                            checkpoint_cycle=checkpoint, prediction_cycle=end,
                            send_cycle=tx, transmit_complete_cycle=tc, **evidence))
    return results


def interrupted(signum, frame):
    raise KeyboardInterrupt("Capture interrupted by signal {}".format(signum))


def run(args):
    if args.record_reference:
        record_reference(args.output, args.lock)
        print(args.output / "protocol.json")
        return
    require(args.build is not None, "A matching firmware build is required")
    if not args.replay:
        require(args.board_reference is not None, "Board reference is required for capture")
        chip = read(args.board_reference)
        guard = uid_guard(chip["uid"])
        addr, size, version = witness_symbol(args.build)
        wire = MELDRT_RECORD if version >= 4 else RECORD
        modes = {WITNESS_HEADER.size + wire.size * len(SEEDS) * m: m for m in (2, 4)}[size]
        binary = args.build / "workload.bin"
        plan = dict(firmware_sha256=sha(binary), elf_sha256=sha(args.build / "workload.elf"),
                    uid=chip["uid"], original_flash=chip["original_flash"],
                    reference_sha256=sha(args.board_reference), witness_address=addr,
                    witness_size=size, witness_version=version, modes=modes,
                    resets=args.resets, capture_delay_ms=5000 if version >= 4 else 1200)
        args.output.mkdir(parents=True, exist_ok=False)
        freeze(args.output / "protocol.json", plan)
        signal.signal(signal.SIGTERM, interrupted)
        with board_session(args.output, plan["original_flash"], plan["uid"], args.lock):
            program(binary, args.output / "program.log", plan["uid"])
            for reset in range(1, args.resets + 1):
                raw = args.output / "reset-{}.bin".format(reset)
                command = (
                    "reset halt; " + guard
                    + "verify_image {} {:#x} bin; ".format(tclpath(binary), FLASH)
                    + "resume; sleep {}; halt; reg pc; mdw 0xe000ed28 2; ".format(
                        plan["capture_delay_ms"])
                    + "dump_image {} {:#x} {}".format(tclpath(raw), addr, size)
                )
                openocd(args.output / "reset-{}.log".format(reset), command)
                freeze(raw.with_suffix(".json"), dict(sha256=sha(raw), reset=reset))
                decode(raw.read_bytes(), modes, version)
    plan = read(args.output / "protocol.json")
    version = plan.get("witness_version", 1)
    require(sha(args.build / "workload.bin") == plan["firmware_sha256"]
            and sha(args.build / "workload.elf") == plan["elf_sha256"]
            and witness_symbol(args.build) == (plan["witness_address"], plan["witness_size"], version),
            "Firmware or witness identity differs")
    restored = next(args.output.glob("connection-*/restored.json"))
    require(read(restored)["flash_sha256"] == plan["original_flash"], "Missing restore proof")
    all_rows = []
    for reset in range(1, plan["resets"] + 1):
        raw = args.output / "reset-{}.bin".format(reset)
        require(sha(raw) == read(raw.with_suffix(".json"))["sha256"], "Capture digest differs")
        reset_rows = decode(raw.read_bytes(), plan["modes"], version)
        all_rows.extend(dict(row, reset=reset) for row in reset_rows)
    summary = {}
    names = MELDRT_MODES if version >= 4 else MODES
    for mode in names[:plan["modes"]]:
        rows = [row for row in all_rows if row["mode"] == mode]
        follow_ups = [row for row in rows if row["follow_up"]]
        summary[mode] = dict(
            jobs=len(rows), follow_up_jobs=len(follow_ups), uart_jobs=len(rows),
            handoffs=sum(row["handoff"] for row in rows),
            follow_up_tx_finish_us=round(median(row["transmit_complete_cycle"]
                                                for row in follow_ups) / 84, 2),
            follow_up_model_finish_us=round(median(row["prediction_cycle"]
                                                   for row in follow_ups) / 84, 2),
            first_stage_us=round(median(row["checkpoint_cycle"] - row["inference_cycle"]
                                       for row in rows) / 84, 2),
        )
        if version >= 4:
            summary[mode]["uart_within_deadline"] = sum(
                row["transmit_complete_cycle"] <= (1000 if mode.startswith("native") else 10000) * 84
                for row in rows)
    result = dict(resets=plan["resets"], modes=summary,
                  isolation_mask=ISOLATION_MASK[version] if plan["modes"] == 4 else 0)
    if version >= 2:
        result.update(witness_version=version, kernel_mask=KERNEL_MASK[version])
    freeze(args.output / "verified.json", dict(summary=result, records=all_rows))
    print(json.dumps(result, indent=2, sort_keys=True))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--build", type=Path)
    cli.add_argument("--output", type=Path, required=True)
    cli.add_argument("--board-reference", type=Path)
    cli.add_argument("--lock", type=Path, default=DEFAULT_LOCK)
    cli.add_argument("--resets", type=int, default=3, choices=range(1, 4))
    action = cli.add_mutually_exclusive_group()
    action.add_argument("--replay", action="store_true")
    action.add_argument("--record-reference", action="store_true")
    run(cli.parse_args())
