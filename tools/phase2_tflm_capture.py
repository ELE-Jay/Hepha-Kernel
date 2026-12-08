"""Run native dual-model controls with the identical recorded TFLM workload."""

import argparse
from itertools import product
import json
from pathlib import Path
import struct

from capture import sram_symbol
from coordination_capture import events
from sensor_capture import decode, MODEL_DEADLINE_US, old_run
from stm32f4 import DEFAULT_LOCK, board_session, freeze, openocd, read, require, sha, tclpath, uid_guard

SRAM = 0x20000000
RAM = ((SRAM, 0x20020000), (0x10000000, 0x10010000))
MODES = {20: "asc-first", 21: "har-first"}


def ram_elf(elf):
    image = elf.read_bytes()
    require(image[:6] == b"\x7fELF\x01\x01", "Expected ELF32 little-endian SRAM image")
    _, machine, _, _, headers = struct.unpack_from("<HHIII", image, 16)
    phsize, count = struct.unpack_from("<HH", image, 42)
    require(machine == 40 and phsize == 32 and count > 0, "Expected Arm program headers")
    vectors = None
    for i in range(count):
        kind, offset, virtual, address, size, _, _, _ = struct.unpack_from("<8I", image, headers+i*phsize)
        if kind != 1 or not size:
            continue
        for base in (virtual, address):
            require(any(start <= base < base+size <= end for start, end in RAM),
                    "ELF load overlaps nonvolatile or unmapped memory")
        require(offset+size <= len(image), "Truncated SRAM image")
        if address <= SRAM and SRAM+8 <= address+size:
            vectors = struct.unpack_from("<II", image, offset+SRAM-address)
    require(vectors is not None, "Missing SRAM reset vector")
    stack, reset = vectors
    require(any(start < stack <= end for start, end in RAM) and SRAM <= reset < 0x20020000
            and reset & 1, "Invalid SRAM boot vector")
    return stack, reset & ~1


def read_run(args):
    base = args.baseline
    build = args.build
    elf = build / "workload.elf"
    source = ("load-segments.txt", "symbols.txt", "workload.elf", "inference-binding.txt")
    binding = {n: sha(build / n) for n in source}
    stack, reset = ram_elf(elf)
    mapping = {name: sram_symbol(build, (symbol,), RAM)[:2] for name, symbol in {
        "request": "HEPHA_SENSOR_REQUEST", "witness": "HEPHA_SENSOR_WITNESS",
        "trace": "HEPHA_COORDINATION_TRACE"}.items()}
    layout = base / "build/f4-recorded-v1/recorded-inputs.json"
    reference_inputs = read(layout)["segments"]
    baseline = read(args.freeze)["artifacts"]
    if not args.replay:
        require(mapping["request"][1] == 16, "Invalid request mailbox")
        args.output.mkdir()
        chip = read(args.board_reference)
        cases = []
        for repeat, segment in product(range(1, 4), range(2)):
            order = (20, 21) if (repeat+segment) & 1 else (21, 20)
            for mode in order:
                cases.append(dict(mode=mode, reset=repeat, segment=segment, id=10000*repeat+100*mode+segment,
                                  name="r{}-{}-s{}".format(repeat, MODES[mode], segment)))
        plan = dict(os=args.os, build=binding, cases=cases, phase1_freeze=sha(args.freeze),
                    input_layout_sha256=sha(layout), uid=chip["uid"], original_flash=chip["original_flash"],
                    deadlines_us=MODEL_DEADLINE_US, placement="SRAM code and HAR, CCM ASC")
        freeze(args.output / "protocol.json", plan)
        with board_session(args.output, plan["original_flash"], plan["uid"], args.lock,
                           args.reference_backup, writes_flash=False):
            guard = uid_guard(plan["uid"])
            for case in cases:
                case_out = args.output / case["name"]
                case_out.mkdir()
                load = "reset halt; " + guard
                load += " load_image {0} 0 elf; verify_image {0} 0 elf;".format(tclpath(elf))
                words = (0x48535251, case["segment"], case["mode"], case["id"])
                load += "".join(" mww {:#x} {:#x};".format(mapping["request"][0]+4*i, w) for i,w in enumerate(words))
                load += " mww 0xe000ed08 {:#x}; reg msp {:#x}; reg xpsr 0x01000000; resume {:#x}; wait_halt 5000;".format(
                    SRAM, stack, reset)
                raw = ["witness", "trace"]
                load += "".join(" dump_image {} {:#x} {};".format(
                    tclpath(case_out / (n+".bin")), *mapping[n]) for n in raw)
                openocd(case_out / "openocd.log", load)
                freeze(case_out / "capture.json", {n: sha(case_out / (n+".bin")) for n in raw})
                verify_case(case_out, case, base, baseline, reference_inputs)
    plan = read(args.output / "protocol.json")
    require(plan["build"] == binding and plan["phase1_freeze"] == sha(args.freeze)
            and plan["input_layout_sha256"] == sha(layout) and plan["deadlines_us"] == MODEL_DEADLINE_US,
            "Frozen native run binding differs")
    proof, = args.output.glob("connection-*/restored.json")
    require(read(proof) == dict(flash_sha256=plan["original_flash"], original_reset_run=True),
            "Missing STM32 firmware readback")
    rows = [dict(case=case, data=verify_case(args.output/case["name"], case, base, baseline, reference_inputs))
            for case in plan["cases"]]
    summary = {}
    for mode, name in MODES.items():
        group = [r["data"] for r in rows if r["case"]["mode"] == mode]
        def late(job):
            return job["end"]-job["due"] > MODEL_DEADLINE_US[job["model"]]
        summary[name] = dict(resets=len(group), uart_frames=sum(len(r["frames"]) for r in group),
                             joint_on_time=sum(not r["tx_late"] and not any(map(late, r["jobs"])) for r in group),
                             uart_late=sum(r["tx_late"] for r in group),
                             har_late=sum(late(j) for r in group for j in r["jobs"] if j["model"] == "har"),
                             asc_late=sum(late(j) for r in group for j in r["jobs"] if j["model"] == "asc"))
    freeze(args.output / "comparison.json", dict(os=plan["os"], protocol_sha256=sha(args.output / "protocol.json"),
                                                 summary=summary, cases=rows))
    print(json.dumps(summary, indent=2))


def verify_case(folder, case, base, baseline, inputs):
    receipt = read(folder / "capture.json")
    require(set(receipt) == {"witness", "trace"} and all(
        sha(folder / (n+".bin")) == digest for n, digest in receipt.items()), "Capture differs")
    original = old_run(base, baseline, "FreeRTOS", dict(case, mode=15))
    trace = (folder / "trace.bin").read_bytes()
    raw = (folder / "witness.bin").read_bytes()
    result = decode(raw, trace, case, inputs[case["segment"]], original)
    _, edges = events(trace)
    require({1, 2, 3} <= {e["thread"] for e in edges if e["kind"] == "dispatch"},
            "Native model workers or UART were not dispatched")
    return result


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    for flag in ("output", "build", "baseline", "freeze"):
        cli.add_argument("--" + flag, type=Path, required=True)
    cli.add_argument("--board-reference", type=Path)
    cli.add_argument("--reference-backup", type=Path)
    cli.add_argument("--lock", type=Path, default=DEFAULT_LOCK)
    cli.add_argument("--os", choices=("FreeRTOS", "Zephyr", "RT-Thread"))
    cli.add_argument("--replay", action="store_true")
    args = cli.parse_args()
    if not args.replay and not (args.board_reference and args.os):
        cli.error("capture requires the pinned board and OS name")
    read_run(args)
