"""Capture and replay the STM32F407 task-domain tests."""

import argparse
import json
from pathlib import Path
import signal
from statistics import median
import struct

from capture import classify, interrupted, sram_symbol
from stm32f4 import (
    DEFAULT_LOCK, FLASH, board_session, freeze, openocd, program, read, require, sha, tclpath, uid_guard,
)

RECORD = struct.Struct("<32I")
COST = struct.Struct("<132I")


def decode_cost(raw):
    magic, done, clock, context, *words = COST.unpack(raw)
    require((magic, done, clock, context) == (0x48504331, 0x444f4e45, 84_000_000, 0),
            f"MPU paired latency control did not complete, state={done:#x}, context={context:#x}")
    require(all(0 < word < 84_000 for word in words), "Missing or stalled round trip")
    return dict(samples_cycles=dict(privileged=words[::2], mpu=words[1::2]))


def decode(raw):
    words = RECORD.unpack(raw)
    magic, done, flags, clock = words[:4]
    require(magic in (0x4d505532, 0x4d505533) and (done, flags, clock) == (0x444f4e45, 0x7f, 84_000_000),
            f"Incomplete task isolation run, state={done:#x}, controls={flags:#x}, context={words[14]:#x}")
    require(words[4:9] == (classify(3), classify(5), 0x51af0011, 0x51af0022, 0x51afee00),
            "Incorrect resumed computation or changed canary")
    require(words[9] == 0, "The privileged supervisor retained a user MPU map")
    a, b, kernel = words[10:13]
    require(0x10000000 <= a < 0x10008000 and a % 128 == 0
            and 0x10000000 <= b < 0x10008000 and b % 64 == 0
            and (a + 128 <= b or b + 64 <= a)
            and 0x20000000 <= kernel < 0x20020000, "Wrong private allocation layout")
    faults = {}
    for slot, (name, expected) in enumerate(
        (("peer_write", a), ("peer_read", b), ("stack_guard", None), ("privileged_data_write", kernel))
    ):
        kind, status, address, requested = words[16 + slot * 4:20 + slot * 4]
        require((kind, status) == (0, 0x82) and address == requested,
                f"{name}: missing MemManage data-access violation")
        if expected is not None:
            require(address == expected, f"{name}: wrong fault address")
        else:
            require(address % 1024 == 0 and 0x10000000 <= address < 0x10008000
                    and address not in (a, b), "Fault was outside the CCM stack-guard test")
        faults[name] = dict(fault="MemManage", status=status, address=address)
    record = dict(faults=faults, completed_user_tasks=2, user_fp_contexts=2,
                  denied_grant_requests=3, private_arenas=2, blocking_receive=True,
                  bounded_receive_timeout=True, notifications=True)
    if magic == 0x4d505533:
        require(words[13] == 0x46500055, "Both FPU contexts were required at the same scheduling point")
        record["overlapping_user_fp_contexts"] = True
    return record


def run(args):
    image = args.build / "workload.bin"
    address, size, symbol = sram_symbol(args.build, ("HEPHA_TASK_MPU_CONTROL", "HEPHA_MPU_COST"))
    costs = symbol == "HEPHA_MPU_COST"
    decoder = decode_cost if costs else decode
    require(size == (COST.size if costs else RECORD.size), "Wrong task isolation witness size")
    binding = dict(image_sha256=sha(image), elf_sha256=sha(args.build / "workload.elf"),
                   witness=[address, size])
    if not args.replay:
        chip = read(args.board_reference)
        plan = dict(binding, resets=args.resets, uid=chip["uid"],
                    original_flash=chip["original_flash"], delay_ms=1500)
        args.output.mkdir(parents=True, exist_ok=False)
        freeze(args.output / "protocol.json", plan)
        signal.signal(signal.SIGTERM, interrupted)
        guard = uid_guard(plan["uid"])
        with board_session(args.output, plan["original_flash"], plan["uid"], args.lock, args.reference_backup):
            program(image, args.output / "program.log", plan["uid"])
            for reset in range(1, plan["resets"] + 1):
                raw = args.output / f"reset-{reset}.bin"
                command = ("reset halt; " + guard
                           + f"verify_image {tclpath(image)} {FLASH:#x} bin; "
                           + f"resume; sleep {plan['delay_ms']}; halt; reg pc; mdw 0xe000ed28 4; "
                           + f"dump_image {tclpath(raw)} {address:#x} {size}")
                openocd(args.output / f"reset-{reset}.log", command)
                freeze(raw.with_suffix(".json"), dict(reset=reset, sha256=sha(raw)))
                decoder(raw.read_bytes())
    plan = read(args.output / "protocol.json")
    require(all(plan.get(key) == value for key, value in binding.items()), "Firmware binding differs")
    restored = next(args.output.glob("connection-*/restored.json"))
    require(read(restored)["flash_sha256"] == plan["original_flash"], "Flash recovery proof differs")
    records = []
    for reset in range(1, plan["resets"] + 1):
        raw = args.output / f"reset-{reset}.bin"
        require(sha(raw) == read(raw.with_suffix(".json"))["sha256"], "Witness digest differs")
        records.append(dict(decoder(raw.read_bytes()), reset=reset))
    if costs:
        summary = dict(resets=plan["resets"], samples_per_arm_per_reset=64, median_us_per_reset=[
            {arm: round(median(values)/84, 3) for arm, values in r["samples_cycles"].items()}
            for r in records
        ])
        freeze(args.output / "verified.json", dict(summary=summary, records=records))
        print(json.dumps(summary, indent=2))
        return
    summary = dict(resets=plan["resets"], contained_faults=sum(len(r["faults"]) for r in records),
                   completed_user_tasks=sum(r["completed_user_tasks"] for r in records),
                   denied_grant_requests=sum(r["denied_grant_requests"] for r in records))
    if all(r.get("overlapping_user_fp_contexts") for r in records):
        summary["overlapping_user_fp_contexts"] = len(records)
    freeze(args.output / "verified.json", dict(summary=summary, records=records))
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--board-reference", type=Path)
    parser.add_argument("--reference-backup", type=Path)
    parser.add_argument("--lock", type=Path, default=DEFAULT_LOCK)
    parser.add_argument("--resets", type=int, default=3, choices=range(1, 4))
    parser.add_argument("--replay", action="store_true")
    args = parser.parse_args()
    if not args.replay and not args.board_reference:
        parser.error("capture requires the board reference")
    run(args)
