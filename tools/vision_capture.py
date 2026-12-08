"""Bind the original NNoM artifacts and verify the Rust kernel's vision replay."""

import argparse
import json
from pathlib import Path
import shutil
import struct

from coordination_capture import events
from prepare_sensor_replay import arm_libraries, finish_link
from sensor_capture import acquire, describe, layout
from stm32f4 import DEFAULT_LOCK, freeze, read, require, sha


HEADER = struct.Struct("<14I")
FRAME = struct.Struct("<3I")


def prepare(args):
    args.output.mkdir(parents=True, exist_ok=False)
    campaign = args.baseline / "runs/f4-vision-v1"
    old = read(campaign / "protocol.json")["firmware"]["freertos"]
    build = args.baseline / "build/tinyml-platform-expansion-v1/f4-freertos-vision"
    require(all(sha(build / name) == digest for name, digest in old.items()),
            "Old NNoM firmware binding differs")
    objects = [build / "obj/model.o"] + sorted((build / "obj").glob("nnom*.o"))
    require(len(objects) > 20, "Missing NNoM engine objects")
    linker_map = (build / "workload.map").read_text()
    require(all(obj.name in linker_map for obj in objects), "Missing object in the archived link map")
    libraries = arm_libraries(args.arm_bin / "arm-none-eabi-gcc",
                              ("libm.a", "libc_nano.a", "libgcc.a", "libnosys.a"))
    finish_link(args.output, dict(engine="archived NNoM MNIST", archive_protocol_sha256=sha(
        campaign / "protocol.json"), original_build=old, source=sha(build / "source-sha256.txt"),
        model_inputs={name: sha(build / "vision-gen" / name) for name in (
            "mnist_weights.h", "mnist_images.h")}), objects + libraries)


def check(raw, stream, case, gold):
    require(len(raw) == HEADER.size + 8*FRAME.size, "Invalid NNoM witness size")
    (magic, status, image, mode, index, began, label, digest, margin, ended,
     frames, elapsed, allocated, brr) = HEADER.unpack_from(raw)
    require((magic, status, image, mode, index) ==
            (0x48565231, 0x444f4e45, case["segment"], case["mode"], case["id"]),
            f"NNoM firmware did not finish: state={status:#x}, context={allocated}")
    require(4000 <= began < ended <= elapsed <= 1_500_000 and brr == 365 and frames == 8*mode
            and (label, digest, allocated) == (gold["label"], gold["digest"], gold["engine_allocated_bytes"]),
            "NNoM clock, output, completion or allocation differs")
    uart = []
    for i in range(8):
        start, end, checksum = FRAME.unpack_from(raw, HEADER.size+i*FRAME.size)
        if not mode:
            require(not (start or end or checksum), "Unexpected frame in isolated NNoM")
            continue
        due = (i+1)*20_000
        expected = (0x51c4a93 ^ (mode*0x487 + i*0x107)) & 0xfffffff
        require(due <= start < end <= elapsed and end-start >= 1300 and checksum == expected,
                "Complete serial frame does not match the vision protocol")
        uart.append(dict(seq=i, due=due, start=start, wire_complete=end))
    _, trace = events(stream)
    require(sum(e["kind"] == "release" for e in trace) == 1 + frames
            and sum(e["kind"] == "wire_complete" for e in trace) == frames,
            "Missing NNoM or UART hardware events")
    return dict(image=image, release_us=4000, start_us=began, end_us=ended, label=label,
                digest=digest, margin=margin, allocated_bytes=allocated, uart=uart, trace_records=len(trace))


def run(args):
    archive = args.baseline / "runs/f4-vision-v1"
    original = read(archive / "protocol.json")
    build = args.output / "build"
    if not args.replay:
        build.mkdir(parents=True, exist_ok=False)
        for name in ("workload.bin", "workload.elf", "symbols.txt"):
            shutil.copyfile(args.build / name, build / name)
        shutil.copyfile(args.prepared / "assets.json", build / "assets.json")
        cases = [dict(reset=reset, mode=mode, segment=image, id=reset*10000+mode*1000+image,
                      name=f"r{reset}-m{mode}-i{image}") for reset, mode, image, _ in original["order"]]
        plan = dict(uid=original["uid"], original_flash=original["original_flash"], cases=cases,
                    flash_load=args.flash_load, build={p.name: sha(p) for p in build.iterdir()},
                    baseline_sha256=sha(archive/"protocol.json"),
                    scope="NNoM engine, original MNIST + 50 Hz UART")
        freeze(args.output / "protocol.json", plan)
        acquire(args.output, plan, layout(build, args.flash_load, not args.flash_load), build, args.lock)
    plan = read(args.output / "protocol.json")
    require(plan["baseline_sha256"] == sha(archive/"protocol.json") and all(
        sha(build / name) == digest for name, digest in plan["build"].items()), "Vision binding differs")
    proof = (next(args.output.glob("connection-*/restored.json")) if plan["flash_load"]
             else args.output / "restored.json")
    require(read(proof) == dict(flash_sha256=plan["original_flash"], original_reset_run=True)
            and all(sha(proof.parent / name) == plan["original_flash"] for name in ("before.bin", "after.bin")),
            "Original Flash readback is inconsistent")
    records = []
    for case in plan["cases"]:
        leaf = args.output / case["name"]
        require(read(leaf / "request.json") == case and all(
            sha(leaf / name) == digest for name, digest in read(leaf/"capture.json").items()),
            "Vision raw record or request differs")
        control_dir = archive / "freertos" / case["name"]
        gold = read(control_dir / "verified.json")
        require(gold["firmware_sha256"] == original["firmware"]["freertos"]["workload.elf"]
                and sha(control_dir / gold["capture"]) == gold["capture_sha256"],
                "Historic NNoM witness differs")
        row = check((leaf/"witness.bin").read_bytes(), (leaf/"trace.bin").read_bytes(), case, gold)
        records.append(dict(case=case, observed=row))
    summary = {}
    for mode in (0, 1):
        group = [r["observed"] for r in records if r["case"]["mode"] == mode]
        wire = [f["wire_complete"]-f["due"] for r in group for f in r["uart"]]
        summary[str(mode)] = dict(resets=3, model_windows=len(group),
                                  response_us=describe([r["end_us"]-4000 for r in group]),
                                  uart=describe(wire), uart_late=sum(v > 20_000 for v in wire))
    freeze(args.output / "verified.json", dict(summary=summary, cases=records))
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--output", type=Path, required=True)
    cli.add_argument("--baseline", type=Path, required=True)
    cli.add_argument("--build", type=Path)
    cli.add_argument("--prepared", type=Path)
    cli.add_argument("--arm-bin", type=Path)
    cli.add_argument("--lock", type=Path, default=DEFAULT_LOCK)
    cli.add_argument("--flash-load", action="store_true")
    mode = cli.add_mutually_exclusive_group()
    mode.add_argument("--prepare", action="store_true")
    mode.add_argument("--replay", action="store_true")
    args = cli.parse_args()
    if args.prepare:
        if not args.arm_bin:
            cli.error("preparing NNoM requires --arm-bin")
        prepare(args)
    else:
        if not args.replay and not (args.build and args.prepared):
            cli.error("capture requires --build and --prepared")
        run(args)
