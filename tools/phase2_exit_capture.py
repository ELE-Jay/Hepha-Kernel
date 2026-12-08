"""Capture and verify the paired Phase II MNIST exit experiment."""

import argparse
import json
from math import ceil
from pathlib import Path
import signal
from statistics import median
import struct

from capture import interrupted, sram_symbol
from phase2_resume_audit import resume_cost, verify_resumed
from phase2_unified_audit import MODES, describe_unified, verify_unified
from phase2_resource_audit import verify_resources
from stm32f4 import (
    DEFAULT_LOCK, FLASH, board_session, freeze, openocd, program, read, require, sha, tclpath, uid_guard,
)

HEADER = struct.Struct("<8I")
RECORD = struct.Struct("<12I")
HZ = 168_000_000


def delta(end, start):
    return (end - start) & 0xffffffff


def verify(raw, oracle):
    tag, done, clk, count, gate, deadline, workspace, fields = HEADER.unpack_from(raw)
    require(tag == 0x48504532 and done == 0x444f4e45,
            "Inference did not finish (witness header {:#x} {:#x})".format(tag, done))
    require((clk, count, gate, deadline, fields) ==
            (HZ, oracle["board_count"], oracle["margin"], HZ*3//4, RECORD.size//4)
            and len(raw) == HEADER.size + count*2*RECORD.size, "Firmware protocol mismatch")
    rows = []
    for trial, values in enumerate(RECORD.iter_unpack(raw[HEADER.size:])):
        case, policy, stages, label, digest, margin, start, finish, stage0, compute, release, valid = values
        require(case == trial//2 and policy == (trial ^ (trial//2)) & 1 and valid == 1,
                "Missing, reordered or unpaired trial")
        sample = oracle["records"][case]
        early = bool(policy and sample["eligible"])
        expected = sample["early"] if early else sample["full"]
        require(stages == (1 if early else 2) and [label, digest, margin] == expected,
                "Wrong output or model path at trial {}".format(trial))
        elapsed = delta(finish, release)
        require(0 < stage0 <= compute <= delta(finish, start) <= elapsed <= deadline,
                "Model timing or deadline differs")
        rows.append(dict(case=case, dataset_index=sample["dataset_index"], policy=policy, label=label,
                         correct=label == sample["label"], early=early, margin=margin, digest=digest,
                         cycles=elapsed, dispatch_cycles=delta(start, release), stage0_cycles=stage0,
                         compute_cycles=compute))
    return workspace, rows


def describe(rows):
    times = sorted(r["cycles"]/(HZ//1_000_000) for r in rows)
    quantile = lambda p: times[ceil(p*len(times))-1]
    return dict(windows=len(rows), correct=sum(r["correct"] for r in rows),
                early=sum(r["early"] for r in rows), median_us=median(times),
                p95_us=quantile(.95), p99_us=quantile(.99))


def run(args):
    args.unified = args.unified or args.resources
    assets = read(args.assets / "assets.json")
    require(all(sha(args.assets / file) == digest for file, digest in assets.items()), "Fixtures differ")
    oracle = read(args.assets / "oracle.json")
    build = args.build
    image = build / "workload.bin"
    symbol = ("HEPHA_PHASE2_UNIFIED" if args.unified
              else "HEPHA_PHASE2_RESUME" if args.resume else "HEPHA_PHASE2_EXIT")
    with_trace = args.resume or args.unified
    address, size, _ = sram_symbol(build, (symbol,))
    binding = dict(firmware_sha256=sha(image), elf_sha256=sha(build / "workload.elf"),
                   symbols_sha256=sha(build / "symbols.txt"), source_sha256=sha(args.source),
                   assets=assets, witness=[address, size])
    if with_trace:
        trace_address, trace_size, _ = sram_symbol(build, ("HEPHA_COORDINATION_TRACE",))
        binding["trace"] = [trace_address, trace_size]
    if args.resources:
        resource_address, resource_size, _ = sram_symbol(build, ("HEPHA_PHASE2_RESOURCES",))
        binding["resources"] = [resource_address, resource_size]

    def verified(raw):
        data = raw.read_bytes()
        if with_trace:
            if args.resources:
                return verify_unified(data, raw.with_suffix(".trace").read_bytes(), oracle, with_sensor=True)
            decoder = verify_unified if args.unified else verify_resumed
            return decoder(data, raw.with_suffix(".trace").read_bytes(), oracle)
        return verify(data, oracle)

    def receipt(raw, reset):
        value = dict(reset=reset, sha256=sha(raw))
        if with_trace:
            value["trace_sha256"] = sha(raw.with_suffix(".trace"))
        if args.resources:
            value["resource_sha256"] = sha(raw.with_suffix(".resources"))
        return value
    def restoration(directory, plan):
        restore, = directory.glob("connection-*/restored.json")
        require(read(restore) == dict(flash_sha256=plan["original_flash"], original_reset_run=True),
                "Missing Flash recovery proof")

    previous = []
    if args.reuse_first:
        plan = read(args.reuse_first / "protocol.json")
        require(all(plan.get(key) == value for key, value in binding.items()), "Reused image or inputs differ")
        restoration(args.reuse_first, plan)
        raw = args.reuse_first / "reset-1.bin"
        require(read(raw.with_suffix(".json")) == receipt(raw, 1), "Reused capture hash differs")
        verified(raw)
        binding["reused_first"] = {"protocol_sha256": sha(args.reuse_first / "protocol.json"),
                                    "capture": receipt(raw, 1)}
        previous.append((args.reuse_first, 1))
    if not args.replay:
        board = read(args.board_reference)
        plan = dict(binding, uid=board["uid"], original_flash=board["original_flash"],
                    resets=3-len(previous), delay_ms=args.delay_ms, clock_hz=HZ)
        args.output.mkdir(parents=True, exist_ok=False)
        freeze(args.output / "protocol.json", plan)
        signal.signal(signal.SIGTERM, interrupted)
        guard = uid_guard(board["uid"])
        with board_session(args.output, plan["original_flash"], plan["uid"], args.lock, args.reference_backup):
            program(image, args.output / "program.log", plan["uid"])
            for reset in range(1, plan["resets"]+1):
                raw = args.output / "reset-{}.bin".format(reset)
                command = ("reset halt; " + guard
                           + "verify_image {} {:#x} bin; resume; ".format(tclpath(image), FLASH)
                           + "sleep {}; halt; reg pc; mdw 0xe000ed28 4; ".format(args.delay_ms)
                           + "dump_image {} {:#x} {}".format(tclpath(raw), address, size))
                if with_trace:
                    command += "; dump_image {} {:#x} {}".format(
                        tclpath(raw.with_suffix(".trace")), trace_address, trace_size)
                if args.resources:
                    command += "; dump_image {} {:#x} {}".format(
                        tclpath(raw.with_suffix(".resources")), resource_address, resource_size)
                openocd(raw.with_suffix(".log"), command, timeout=args.delay_ms//1000+25)
                freeze(raw.with_suffix(".json"), receipt(raw, reset))
                verified(raw)
    plan = read(args.output / "protocol.json")
    require(all(plan.get(key) == value for key, value in binding.items()), "Frozen build binding differs")
    restoration(args.output, plan)
    per_reset, all_rows = {}, []
    resources = []
    labels = MODES if args.unified else ("continuous", "suspend-resume") if args.resume else ("full", "quality-gated")
    describe_arm = describe_unified if args.unified else describe
    captures = previous + [(args.output, r) for r in range(1, plan["resets"]+1)]
    for reset, (directory, raw_reset) in enumerate(captures, 1):
        raw = directory / "reset-{}.bin".format(raw_reset)
        require(read(raw.with_suffix(".json")) == receipt(raw, raw_reset), "Capture hash differs")
        workspace, rows = verified(raw)
        if args.resources:
            resources.append(verify_resources(raw.with_suffix(".resources").read_bytes(),
                raw.with_suffix(".trace").read_bytes(), rows, image.stat().st_size))
        all_rows.extend(dict(row, reset=reset) for row in rows)
        per_reset[str(reset)] = {arm: describe_arm([r for r in rows if r["policy"] == policy])
                                 for policy, arm in enumerate(labels)}
    result = dict(resets=len(captures), cases=len(rows)//len(labels),
                  per_reset=per_reset, arms={
                      arm: describe_arm([r for r in all_rows if r["policy"] == policy])
                      for policy, arm in enumerate(labels)})
    if workspace is not None:
        result["activation_workspace_bytes"] = workspace
    if args.resume:
        result["continuation"] = resume_cost(all_rows)
    if args.resources:
        result["resources_per_reset"] = resources
    freeze(args.output / "verified.json", dict(summary=result, records=all_rows))
    print(json.dumps({k: v for k, v in result.items() if k != "per_reset"}, indent=2))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    for flag in ("output", "build", "assets", "source"):
        cli.add_argument("--" + flag, type=Path, required=True)
    cli.add_argument("--board-reference", type=Path)
    cli.add_argument("--reference-backup", type=Path)
    cli.add_argument("--lock", type=Path, default=DEFAULT_LOCK)
    cli.add_argument("--delay-ms", type=int, default=24000)
    cli.add_argument("--replay", action="store_true")
    study = cli.add_mutually_exclusive_group()
    study.add_argument("--resume", action="store_true")
    study.add_argument("--unified", action="store_true")
    study.add_argument("--resources", action="store_true")
    cli.add_argument("--reuse-first", type=Path)
    args = cli.parse_args()
    if not args.replay and not args.board_reference:
        cli.error("capture requires the pinned board reference")
    run(args)
