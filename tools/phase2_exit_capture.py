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
from phase2_resource_audit import verify_protection, verify_resources
from phase3_native_f407_audit import native_memory, verify_native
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
    args.protected = args.protected or args.sustain
    args.unified = args.unified or args.resources or args.protected or args.fine or args.formal
    with_resources = args.resources or args.protected or args.formal
    assets = read(args.assets / "assets.json")
    require(all(sha(args.assets / file) == digest for file, digest in assets.items()), "Fixtures differ")
    oracle = read(args.assets / "oracle.json")
    build = args.build
    image = build / "workload.bin"
    symbol = ("HEPHA_PHASE3_NATIVE" if args.native else "HEPHA_PHASE2_UNIFIED" if args.unified
              else "HEPHA_PHASE2_RESUME" if args.resume else "HEPHA_PHASE2_EXIT")
    with_trace = args.resume or args.unified or args.native
    address, size, _ = sram_symbol(build, (symbol,))
    binding = dict(firmware_sha256=sha(image), elf_sha256=sha(build / "workload.elf"),
                   symbols_sha256=sha(build / "symbols.txt"), source_sha256=sha(args.source),
                   assets=assets, witness=[address, size])
    if args.native:
        binding["native_os"] = args.native
        binding["native_model_binding"] = sha(build / "inference-binding.txt")
    if with_trace:
        trace_address, trace_size, _ = sram_symbol(build, ("HEPHA_COORDINATION_TRACE",))
        binding["trace"] = [trace_address, trace_size]
    if with_resources:
        resource_address, resource_size, _ = sram_symbol(build, ("HEPHA_PHASE2_RESOURCES",))
        binding["resources"] = [resource_address, resource_size]
    if args.formal or args.sustain:
        binding["study"] = "protected-endurance" if args.sustain else "formal-unified"
    if args.protected:
        protection_address, protection_size, _ = sram_symbol(build, ("HEPHA_PHASE3_PROTECTION",))
        binding["protection"] = [protection_address, protection_size]

    def verified(raw):
        data = raw.read_bytes()
        if with_trace:
            if args.native:
                return verify_native(data, raw.with_suffix(".trace").read_bytes(), oracle)
            if args.fine:
                return verify_unified(data, raw.with_suffix(".trace").read_bytes(), oracle, fine=True)
            if with_resources:
                return verify_unified(data, raw.with_suffix(".trace").read_bytes(), oracle, with_sensor=True,
                                      protected=args.protected, fine=args.sustain, formal=args.formal)
            decoder = verify_unified if args.unified else verify_resumed
            return decoder(data, raw.with_suffix(".trace").read_bytes(), oracle)
        return verify(data, oracle)

    def receipt(raw, reset):
        value = dict(reset=reset, sha256=sha(raw))
        if with_trace:
            value["trace_sha256"] = sha(raw.with_suffix(".trace"))
        if with_resources:
            value["resource_sha256"] = sha(raw.with_suffix(".resources"))
        if args.protected:
            value["protection_sha256"] = sha(raw.with_suffix(".protection"))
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
    if args.reuse_run:
        directory = args.reuse_run
        plan = read(directory / "protocol.json")
        require(all(plan.get(key) == value for key, value in binding.items()), "Reused image or inputs differ")
        if args.reuse_recovery:
            recovery = read(args.reuse_recovery)
            backup = Path(recovery["restored_from"])
            require(backup.parent.parent.resolve() == directory.resolve()
                    and read(directory / "chip.json") == plan["uid"]
                    and recovery["original_reset_run"]
                    and recovery["flash_sha256"] == sha(backup) == plan["original_flash"],
                    "Recovery record does not identify the interrupted acquisition")
        else:
            restoration(directory, plan)
        receipts = []
        for reset in range(1, plan["resets"] + 1):
            raw = directory / f"reset-{reset}.bin"
            if not raw.with_suffix(".json").is_file():
                break
            recorded = receipt(raw, reset)
            require(read(raw.with_suffix(".json")) == recorded, "Reused capture hash differs")
            verified(raw)
            receipts.append(recorded)
            previous.append((directory, reset))
        require(receipts and (args.replay or len(previous) < args.resets),
                "Expected a nonempty prefix and remaining resets")
        binding["reused_run"] = dict(protocol_sha256=sha(directory / "protocol.json"), captures=receipts,
                                     recovery_sha256=sha(args.reuse_recovery) if args.reuse_recovery else None)
    if not args.replay:
        board = read(args.board_reference)
        if args.reuse_run:
            reused_plan = read(args.reuse_run / "protocol.json")
            require(all(board[key] == reused_plan[key] for key in ("uid", "original_flash"))
                    and args.delay_ms == reused_plan["delay_ms"], "Reused board or reset delay differs")
        plan = dict(binding, uid=board["uid"], original_flash=board["original_flash"],
                    resets=args.resets-len(previous), delay_ms=args.delay_ms, clock_hz=HZ)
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
                           + ("wait_halt {}; reg pc; mdw 0xe000ed28 4; " if args.sustain
                              else "sleep {}; halt; reg pc; mdw 0xe000ed28 4; ").format(args.delay_ms)
                           + "dump_image {} {:#x} {}".format(tclpath(raw), address, size))
                if with_trace:
                    command += "; dump_image {} {:#x} {}".format(
                        tclpath(raw.with_suffix(".trace")), trace_address, trace_size)
                if with_resources:
                    command += "; dump_image {} {:#x} {}".format(
                        tclpath(raw.with_suffix(".resources")), resource_address, resource_size)
                if args.protected:
                    command += "; dump_image {} {:#x} {}".format(
                        tclpath(raw.with_suffix(".protection")), protection_address, protection_size)
                openocd(raw.with_suffix(".log"), command, timeout=args.delay_ms//1000+25)
                freeze(raw.with_suffix(".json"), receipt(raw, reset))
                verified(raw)
    plan = read(args.output / "protocol.json")
    require(all(plan.get(key) == value for key, value in binding.items()), "Frozen build binding differs")
    restoration(args.output, plan)
    per_reset, all_rows = {}, []
    resources = []
    labels = (("uart-first",) if args.native else MODES if args.unified else
              ("continuous", "suspend-resume") if args.resume else ("full", "quality-gated"))
    describe_arm = describe_unified if args.unified or args.native else describe
    captures = previous + [(args.output, r) for r in range(1, plan["resets"]+1)]
    for reset, (directory, raw_reset) in enumerate(captures, 1):
        raw = directory / "reset-{}.bin".format(raw_reset)
        require(read(raw.with_suffix(".json")) == receipt(raw, raw_reset), "Capture hash differs")
        workspace, rows = verified(raw)
        if with_resources:
            passes = 640 if args.sustain else 1 if args.protected else 3 if args.formal else 20
            stats = verify_resources(raw.with_suffix(".resources").read_bytes(),
                raw.with_suffix(".trace").read_bytes(), rows, image.stat().st_size,
                passes=passes, protected=args.protected)
            if args.protected:
                stats["protection"] = verify_protection(raw.with_suffix(".protection").read_bytes(), rows, passes)
            require(not args.sustain or stats["seconds"] >= 1800, "Endurance run lasted under 30 minutes")
            resources.append(stats)
        if args.native:
            stats = native_memory(raw.read_bytes())
            if stats is not None:
                resources.append(stats)
        all_rows.extend(dict(row, reset=reset) for row in rows)
        per_reset[str(reset)] = {arm: describe_arm(group) for policy, arm in enumerate(labels)
                                 for group in ([r for r in rows if r["policy"] == policy],) if group}
    result = dict(resets=len(captures), cases=(6 if args.native else len(rows)//len(labels)),
                  per_reset=per_reset, arms={arm: describe_arm(group) for policy, arm in enumerate(labels)
                      for group in ([r for r in all_rows if r["policy"] == policy],) if group})
    if workspace is not None:
        result["activation_workspace_bytes"] = workspace
    if args.resume:
        result["continuation"] = resume_cost(all_rows)
    if resources:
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
    cli.add_argument("--resets", type=int, choices=range(1, 11), default=3)
    cli.add_argument("--replay", action="store_true")
    study = cli.add_mutually_exclusive_group()
    study.add_argument("--resume", action="store_true")
    study.add_argument("--unified", action="store_true")
    study.add_argument("--resources", action="store_true")
    study.add_argument("--protected", action="store_true")
    study.add_argument("--fine", action="store_true")
    study.add_argument("--native", choices=("FreeRTOS", "Zephyr", "RT-Thread"))
    study.add_argument("--formal", action="store_true")
    study.add_argument("--sustain", action="store_true")
    reuse = cli.add_mutually_exclusive_group()
    reuse.add_argument("--reuse-first", type=Path)
    reuse.add_argument("--reuse-run", type=Path)
    cli.add_argument("--reuse-recovery", type=Path)
    args = cli.parse_args()
    if args.reuse_recovery and not args.reuse_run:
        cli.error("--reuse-recovery requires --reuse-run")
    if not args.replay and not args.board_reference:
        cli.error("capture requires the pinned board reference")
    run(args)
