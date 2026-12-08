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
DMA_RECORD = struct.Struct("<15I")
SEEDS = tuple(range(1, 9))
MODES = ("native-fixed", "native-checkpoint", "wamr-fixed", "wamr-checkpoint")
MELDRT_MODES = ("native-fixed", "native-meldrt", "wasm-fixed", "wasm-meldrt")
CLOCK_HZ = 84_000_000
MASK32 = (1 << 32) - 1
WITNESS_VERSIONS = {"MELDRT_WITNESS": 1, "HEPHA_WITNESS": 2,
                    "HEPHA_KERNEL_WITNESS": 3, "HEPHA_EXECUTION_WITNESS": 4,
                    "HEPHA_MELDRT_WITNESS": 5, "HEPHA_DMA_WITNESS": 6, "HEPHA_MPU_HOST_WITNESS": 7,
                    "HEPHA_MULTIMODEL_WITNESS": 8, "HEPHA_PROGRESS_WITNESS": 9,
                    "HEPHA_USER_HOST_WITNESS": 10}
WITNESS_MAGIC = {1: 0x4d525431, 2: 0x48455032, 3: 0x48455033, 4: 0x48455034,
                 5: 0x48455035, 6: 0x48455036, 7: 0x48455037, 8: 0x48455038, 9: 0x48455039,
                 10: 0x4845503a}
ISOLATION_MASK = {version: 0xfff for version in WITNESS_VERSIONS.values()}
ISOLATION_MASK[1] = 0xff
KERNEL_MASK = {1: 0, 2: 3, 3: 0x1f, 4: 0x1f, 5: 0xff, 6: 0x1ff, 7: 0x3ff, 8: 0x7ff,
               9: 0x7ff, 10: 0x7ff}
MPU_CONTROL = struct.Struct("<4I")
MULTIMODEL_CONTROL = {8: struct.Struct("<38I"), 9: struct.Struct("<42I")}
MULTIMODEL_SEEDS = (1, 3, 2)


def record_layout(version):
    if version >= 6:
        return DMA_RECORD
    return MELDRT_RECORD if version >= 4 else RECORD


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


def sram_symbol(build, names, regions=((0x20000000, 0x20020000),)):
    for line in (build / "symbols.txt").read_text().splitlines():
        values = line.split()
        if len(values) == 4 and values[3] in names:
            addr, size = (int(value, 16) for value in values[:2])
            require(any(lo <= addr < addr + size <= hi for lo, hi in regions), "Witness outside SRAM")
            return addr, size, values[3]
    raise ValueError("Missing firmware witness: {}".format(", ".join(names)))


def witness_symbol(build):
    addr, size, name = sram_symbol(build, WITNESS_VERSIONS)
    return addr, size, WITNESS_VERSIONS[name]


def mpu_witness(build):
    address, size, _ = sram_symbol(build, ("HEPHA_MPU_CONTROL",))
    require(size == MPU_CONTROL.size, "Unexpected MPU control size")
    return [address, size]


def mpu_decode(path, version=9):
    seed, prediction, fault, peer_canary = MPU_CONTROL.unpack(path.read_bytes())
    require(seed == 3 and prediction == classify(seed), "Unprivileged inference differs")
    if version >= 10:
        require(fault == 0x55534552 and peer_canary == 64, "Scheduled user task did not return")
        return dict(seed=seed, prediction=prediction, outcome="returned", private_arena_bytes=64)
    require(fault == 0x82 and peer_canary == 0x51afe016, "MPU domain control differs")
    return dict(seed=seed, prediction=prediction, fault_status=fault, canary=peer_canary)


def multimodel_witness(build, version):
    address, size, _ = sram_symbol(build, ("HEPHA_MULTIMODEL_CONTROL",))
    require(size == MULTIMODEL_CONTROL[min(version, 9)].size * 2 * len(MULTIMODEL_SEEDS),
            "Unexpected two-stream witness size")
    return [address, size]


def multimodel_decode(path, version):
    trials = []
    for trial, words in enumerate(MULTIMODEL_CONTROL[min(version, 9)].iter_unpack(path.read_bytes())):
        (seed, adaptive, timed, prefix_start, branch_at, released, peer_start, event, decision_at,
         branch, prefix_hash, ended, unit_us) = words[:13]
        require((seed, adaptive, timed) == (
            MULTIMODEL_SEEDS[trial % 3], trial >= 3, trial % 3 == 2), "Two-stream scenario differs")
        require(prefix_start < branch_at <= ended and 0 < released <= peer_start < ended
                and unit_us > 0, "Two-stream release or model timestamps differ")
        require((released >= 200 * 84 and released > prefix_start if timed else released <= prefix_start),
                "Timer release was not observed during the timed case")
        require(branch == int(classify(seed) & 0x7fffffff < 2000)
                and prefix_hash == (refine(seed) ^ refine(seed + 97)),
                "Two-stream branch or prefix digest differs")
        require(event in (0, 1, 2, 3) and (not event or adaptive), "Unexpected scheduling event")
        if event:
            require(released <= decision_at <= peer_start, "Handoff occurred before peer eligibility")
            if event == 1:
                require(peer_start < prefix_start, "Early lookahead did not run the peer before the prefix")
            else:
                require(branch_at <= decision_at, "Handoff preceded branch publication")
        else:
            require(decision_at == 0, "Unexpected scheduling timestamp")
        slots = []
        for slot in range(5):
            digest, publish, tx, dma, wire = words[13 + slot * 5:18 + slot * 5]
            if slot in (1, 2) and branch == 0:
                require((digest, publish, tx, dma, wire) == (0,) * 5, "Unexpected short-branch record")
                continue
            expected = (refine(seed + 2000 + slot - 3) if slot >= 3
                        else (refine(seed + 1000 + slot) if branch else prefix_hash))
            require(digest == expected, "Two-stream output digest differs")
            require((peer_start if slot >= 3 else branch_at) <= publish <= tx < dma < wire <= ended,
                    "Record was sent before publication or outside the observed round")
            require(wire - tx >= 670 * 84, "Record finished sooner than expected for 8N1 UART")
            slots.append(dict(slot=slot, digest=digest, publish=publish, tx=tx, dma=dma, wire=wire))
        by_wire = sorted(slots, key=lambda row: row["tx"])
        require(all(a["wire"] <= b["tx"] for a, b in zip(by_wire, by_wire[1:])),
                "Overlapping records on one UART")
        row = dict(seed=seed, adaptive=bool(adaptive), timer_release=bool(timed),
                   prefix_start=prefix_start, branch=branch, branch_cycle=branch_at,
                   peer_release=released, peer_start=peer_start, handoff_event=event,
                   decision_cycle=decision_at, elapsed=ended, warmup_unit_us=unit_us, records=slots)
        if version >= 9:
            plans, observed, release_order, progress_order = words[38:]
            require(0 <= plans <= 2 and (plans == 0 or (adaptive and branch and observed > 0
                    and release_order in (0, 1, 2) and progress_order in (0, 1))),
                    "Invalid incremental release evaluation")
            if adaptive and timed:
                require(plans or event == 2, "Live timer release never reached the adaptive policy")
            if event == 3:
                require(plans and (release_order == 1 or progress_order == 1),
                        "Handoff lacks a live progress decision")
            row["progress_plan"] = dict(evaluations=plans, sample_us=observed,
                                        release_order=release_order, progress_order=progress_order)
        trials.append(row)
    require(len(trials) == 2 * len(MULTIMODEL_SEEDS)
            and any(t["handoff_event"] for t in trials), "Two-stream dispatch was not exercised")
    return trials


def checkpoint_evidence(mode, follow_up, inference, checkpoint, values, dma):
    remaining, peer_due, report_due = values
    if mode % 2 == 0 or not follow_up:
        require(values == (0, 0, 0), "Unexpected MeldRT input in a fixed or short job")
        return False, {}
    expected = (1000, 6000) if mode < 2 else (10000, 1500000)
    expected_remaining = ((checkpoint - inference + 83) // 84) * 64
    require((peer_due, report_due) == expected and remaining == expected_remaining,
            "MeldRT deadline or continuation estimate differs")
    now = checkpoint // 84
    if dma:
        peer_wire = now + 30 + 695
        overlap_end = max(now + 30 + remaining, peer_wire)
        report_first = now + remaining + 30 + 695
        selected = (remaining > 0 and peer_wire <= peer_due and overlap_end <= report_due
                    and (report_first > peer_due or overlap_end < report_first))
    else:
        peer_first = now + 800
        report_first = now + remaining + 800
        selected = remaining > 0 and peer_first <= peer_due < report_first <= report_due
    return selected, dict(estimated_continuation_us=remaining,
                          peer_deadline_us=peer_due, report_deadline_us=report_due)


def decode(raw, modes, version):
    wire = record_layout(version)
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
            selected, evidence = checkpoint_evidence(mode, follow_up, inference, checkpoint,
                                                      record[11:14], version >= 6)
        require(handoff == int(selected), "Unexpected dispatch decision")
        if version >= 6:
            require(tx < record[14] < tc, "DMA completion did not precede USART wire completion")
            evidence["dma_complete_cycle"] = record[14]
        if handoff:
            require(checkpoint <= tx < end and (version >= 6 or tc < end),
                    "Sender was not dispatched at inference checkpoint")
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
        wire = record_layout(version)
        modes = {WITNESS_HEADER.size + wire.size * len(SEEDS) * m: m for m in (2, 4)}[size]
        binary = args.build / "workload.bin"
        plan = dict(firmware_sha256=sha(binary), elf_sha256=sha(args.build / "workload.elf"),
                    uid=chip["uid"], original_flash=chip["original_flash"],
                    reference_sha256=sha(args.board_reference), witness_address=addr,
                    witness_size=size, witness_version=version, modes=modes,
                    resets=args.resets, capture_delay_ms=5000 if version >= 4 else 1200)
        if version >= 7:
            plan["mpu_witness"] = mpu_witness(args.build)
        if version >= 8:
            plan["multimodel_witness"] = multimodel_witness(args.build, version)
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
                if version >= 7:
                    mpu = raw.with_suffix(".mpu")
                    command += "; dump_image {} {:#x} {}".format(
                        tclpath(mpu), *plan["mpu_witness"])
                    debug_addr, debug_size, _ = sram_symbol(args.build, ("HEPHA_DMA_FAILURE",))
                    command += "; dump_image {} {:#x} {}".format(
                        tclpath(raw.with_suffix(".dma-diagnostics")), debug_addr, debug_size)
                if version >= 8:
                    multi = raw.with_suffix(".multimodel")
                    command += "; dump_image {} {:#x} {}".format(
                        tclpath(multi), *plan["multimodel_witness"])
                openocd(args.output / "reset-{}.log".format(reset), command)
                receipt = dict(sha256=sha(raw), reset=reset)
                if version >= 7:
                    receipt["mpu_sha256"] = sha(mpu)
                    mpu_decode(mpu, version)
                if version >= 8:
                    receipt["multimodel_sha256"] = sha(multi)
                    multimodel_decode(multi, version)
                freeze(raw.with_suffix(".json"), receipt)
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
    mpu_checks = []
    multimodel_trials = []
    if version >= 7:
        require(plan["mpu_witness"] == mpu_witness(args.build), "MPU witness identity differs")
    if version >= 8:
        require(plan["multimodel_witness"] == multimodel_witness(args.build, version),
                "Two-stream witness identity differs")
    for reset in range(1, plan["resets"] + 1):
        raw = args.output / "reset-{}.bin".format(reset)
        receipt = read(raw.with_suffix(".json"))
        require(sha(raw) == receipt["sha256"], "Capture digest differs")
        if version >= 7:
            mpu = raw.with_suffix(".mpu")
            require(sha(mpu) == receipt["mpu_sha256"], "MPU capture digest differs")
            mpu_checks.append(dict(mpu_decode(mpu, version), reset=reset))
        if version >= 8:
            multi = raw.with_suffix(".multimodel")
            require(sha(multi) == receipt["multimodel_sha256"], "Two-stream capture digest differs")
            multimodel_trials.extend(dict(row, reset=reset) for row in multimodel_decode(multi, version))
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
        if version >= 6:
            peer_due, report_due = (1000, 6000) if mode.startswith("native") else (10000, 1500000)
            summary[mode]["joint_on_time"] = sum(
                row["transmit_complete_cycle"] <= peer_due * 84
                and row["prediction_cycle"] <= report_due * 84 for row in rows)
            summary[mode]["prediction_finished_during_dma_tx"] = sum(
                row["send_cycle"] < row["prediction_cycle"] < row["transmit_complete_cycle"]
                for row in rows)
    result = dict(resets=plan["resets"], modes=summary,
                  isolation_mask=ISOLATION_MASK[version] if plan["modes"] == 4 else 0)
    if version >= 2:
        result.update(witness_version=version, kernel_mask=KERNEL_MASK[version])
    if version >= 7:
        result["mpu_checks"] = mpu_checks
    verified = dict(summary=result, records=all_rows)
    if version >= 8:
        verified["multimodel"] = multimodel_trials
        result["multimodel"] = dict(
            trials=len(multimodel_trials), records=sum(len(t["records"]) for t in multimodel_trials),
            handoffs=sum(bool(t["handoff_event"]) for t in multimodel_trials),
            timer_releases=sum(t["timer_release"] for t in multimodel_trials),
        )
        if version >= 9:
            result["multimodel"]["progress_evaluations"] = sum(
                t["progress_plan"]["evaluations"] for t in multimodel_trials)
    freeze(args.output / "verified.json", verified)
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
