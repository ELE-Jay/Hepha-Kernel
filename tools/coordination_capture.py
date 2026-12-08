"""Capture and replay the STM32F407 inference and USART/DMA scheduling control."""

import argparse
import json
from pathlib import Path
import shutil
import signal
from statistics import median
import struct

from capture import MASK32, classify, interrupted, refine, sram_symbol
from stm32f4 import (
    DEFAULT_LOCK, FLASH, board_session, freeze, openocd, program, read, require, sha,
    tclpath, uid_guard,
)


FREQUENCY = 84_000_000
BAUD = 115200
TRIALS = 16
HEADER = struct.Struct("<6I")
WITNESS = struct.Struct("<9I")
TRACE_HEADER = struct.Struct("<4I")
EVENT = struct.Struct("<3I")
KINDS = (None, "ready", "dispatch", "preempt", "block", "resume", "thread_exit",
         "release", "finish", "stage_begin", "stage_end", "handoff", "wire_queue",
         "wire_start", "dma_complete", "wire_complete", "irq_enter", "irq_exit",
         "operator_begin", "operator_end", "early_exit", "inference_suspend", "inference_resume",
         "inference_cancel", "sensor_sample")
ARM_DUE = dict(model=6 * FREQUENCY // 1000, uart=FREQUENCY // 1000)


def events(raw):
    magic, count, overflow, origin = TRACE_HEADER.unpack_from(raw)
    capacity = (len(raw) - TRACE_HEADER.size) // EVENT.size
    require(magic == 0x48545232 and 0 < count <= capacity and overflow == 0,
            f"Trace incomplete: state {magic:#x}, records={count}, lost={overflow}")
    frame = raw[TRACE_HEADER.size:TRACE_HEADER.size + EVENT.size * count]
    require(len(frame) == EVENT.size * count, "Truncated trace")
    decoded = []
    for cycle, packed, detail in EVENT.iter_unpack(frame):
        kind = packed & 255
        require(0 < kind < len(KINDS) and packed >> 16 == 0, "Unexpected event kind or core")
        require(not decoded or cycle >= decoded[-1]["cycle"], "Trace clock moved backwards")
        decoded.append(dict(cycle=cycle, kind=KINDS[kind], core=0,
                            thread=(packed >> 8) & 255, detail=detail))
    return origin, decoded


def only(records, kind, thread=None):
    matched = [row for row in records if row["kind"] == kind
               and (thread is None or row["thread"] == thread)]
    require(len(matched) == 1, f"Expected one {kind} for thread {thread}, found {len(matched)}")
    return matched[0]


def first_dispatch(records, thread, release):
    found = next((r["cycle"] for r in records if r["kind"] == "dispatch"
                  and r["thread"] == thread and r["cycle"] >= release), None)
    require(found is not None, f"No observed dispatch for thread {thread}")
    return found


def decode(witness, trace):
    require(len(witness) == HEADER.size + TRIALS * WITNESS.size, "Wrong witness size")
    magic, complete, clock, count, fault, baud = HEADER.unpack_from(witness)
    require((magic, complete, clock, count, fault, baud)
            == (0x48534331, 0x444f4e45, FREQUENCY, TRIALS, 0, BAUD),
            f"Workload incomplete: state={complete:#x}, completed={count}, fault/line={fault:#x}")
    origin, stream = events(trace)
    releases = [i for i, row in enumerate(stream) if row["kind"] == "release"]
    require(len(releases) == TRIALS * 2, "Missing or duplicate job releases")
    rows = []
    for trial, record in enumerate(WITNESS.iter_unpack(witness[HEADER.size:])):
        first, tail, estimate, choice, raw_start, raw_dma, raw_tc, observed, aware = record
        seed = trial // 2 + 1
        expected = classify(seed)
        follow_up = expected & 0x7fffffff < 2000
        require(aware == (trial ^ (trial // 2)) & 1 and choice in (0, 1),
                "Policy or trace witness differs")
        require(first == expected and tail == (refine(seed) if follow_up else 0),
                "Classifier or refinement output differs from the independent oracle")
        require(bool(estimate) == follow_up and observed > 0, "Missing measured inference progress")
        start, dma, tc = ((value - origin) & MASK32 for value in (raw_start, raw_dma, raw_tc))
        a, b = releases[trial * 2:trial * 2 + 2]
        end = releases[trial * 2 + 2] if trial + 1 < TRIALS else len(stream)
        rows_for_trial = stream[a:end]
        model_release, uart_release = (stream[i] for i in (a, b))
        require((model_release["detail"], uart_release["detail"]) == (trial * 2 + 1, trial * 2 + 2),
                "Job IDs disagree with the input order")
        model, uart = model_release["thread"], uart_release["thread"]
        require(model != uart, "Model and UART must run as separate threads")
        model_start = first_dispatch(rows_for_trial, model, model_release["cycle"])
        uart_start = first_dispatch(rows_for_trial, uart, uart_release["cycle"])
        model_done = only(rows_for_trial, "finish", model)
        uart_done = only(rows_for_trial, "finish", uart)
        require((model_done["detail"], uart_done["detail"]) == (trial * 2 + 1, trial * 2 + 2),
                "Completions do not match released jobs")
        model_latency = model_done["cycle"] - model_release["cycle"]
        uart_latency = tc - uart_release["cycle"]
        staged = [(r["kind"], r["detail"], r["cycle"]) for r in rows_for_trial
                  if r["thread"] == model and r["kind"] in (
                      "stage_begin", "stage_end", "operator_begin", "operator_end")]
        stage_kinds = ("stage_begin", "operator_begin", "operator_end", "stage_end")
        expected_stages = [(kind, i) for i in range(1 + follow_up) for kind in stage_kinds]
        require([(k, i) for k, i, _ in staged] == expected_stages
                and model_start <= staged[0][2] < staged[-1][2] <= model_done["cycle"],
                "Missing or unordered real model stages")
        scheduled = [r for r in rows_for_trial if r["kind"] == "handoff"]
        require(len(scheduled) == choice, "Trace and recorded handoff disagree")
        if choice:
            event = scheduled[0]
            require(aware and follow_up and event["thread"] == model and event["detail"] == uart
                    and staged[3][2] <= event["cycle"] <= uart_start < staged[4][2],
                    "Handoff did not dispatch the UART thread from the legal model boundary")
        queued = only(rows_for_trial, "wire_queue")
        transmit = only(rows_for_trial, "wire_start")
        dma_event = only(rows_for_trial, "dma_complete")
        tc_event = only(rows_for_trial, "wire_complete")
        require(queued["detail"] == transmit["detail"] == 8
                and uart_start <= queued["cycle"] <= start <= transmit["cycle"]
                < dma <= dma_event["cycle"] < tc <= tc_event["cycle"] <= uart_done["cycle"]
                and tc - start >= 670 * FREQUENCY // 1_000_000,
                "DMA and USART evidence does not match a physical 8-byte transmission")
        irq = []
        for row in rows_for_trial:
            if row["kind"] == "irq_enter":
                irq.append(row["detail"])
            elif row["kind"] == "irq_exit":
                require(bool(irq) and irq.pop() == row["detail"], "Unbalanced interrupt trace")
        require(not irq, "Unfinished interrupt")
        rows.append(dict(
            seed=seed, policy="stage-aware" if aware else "fixed-model-first", follow_up=follow_up,
            handoff=bool(choice), inferred_remaining_cycles=estimate, stage0_elapsed_cycles=observed,
            model=dict(release=model_release["cycle"], dispatch=model_start,
                       finish=model_done["cycle"], latency_cycles=model_latency,
                       deadline_met=0 < model_latency <= ARM_DUE["model"]),
            uart=dict(release=uart_release["cycle"], dispatch=uart_start, tx_start=start,
                      dma_complete=dma, wire_complete=tc, latency_cycles=uart_latency,
                      deadline_met=0 < uart_latency <= ARM_DUE["uart"]),
            pair_completion_cycles=max(model_done["cycle"], tc) - model_release["cycle"],
        ))
    return rows


def view(rows):
    out = {}
    for policy in ("fixed-model-first", "stage-aware"):
        selected = [row for row in rows if row["policy"] == policy]
        out[policy] = dict(
            trials=len(selected), handoffs=sum(x["handoff"] for x in selected),
            joint_on_time=sum(x["model"]["deadline_met"] and x["uart"]["deadline_met"] for x in selected),
            model_misses=sum(not x["model"]["deadline_met"] for x in selected),
            uart_misses=sum(not x["uart"]["deadline_met"] for x in selected),
            median_pair_us=round(median(x["pair_completion_cycles"] for x in selected) / 84, 2),
            median_model_us=round(median(x["model"]["latency_cycles"] for x in selected) / 84, 2),
            median_uart_us=round(median(x["uart"]["latency_cycles"] for x in selected) / 84, 2),
        )
    return out


def run(args):
    output = args.output
    if not args.replay:
        output.mkdir(parents=True, exist_ok=False)
        copied = output / "build"
        copied.mkdir()
        for name in ("workload.bin", "workload.elf", "symbols.txt"):
            shutil.copyfile(args.build / name, copied / name)
        shutil.copyfile(args.build_receipt, copied / "build-receipt.json")
    build = output / "build"
    image = build / "workload.bin"
    signals = {name: sram_symbol(build, (symbol,))[:2] for name, symbol in (
        ("witness", "HEPHA_SCHEDULE_WITNESS"), ("trace", "HEPHA_COORDINATION_TRACE"))}
    assets = {p.name: sha(p) for p in sorted(build.iterdir())}
    if not args.replay:
        chip = read(args.board_reference)
        plan = dict(assets=assets, symbols={k: list(v) for k, v in signals.items()}, delay_ms=350,
                    clock_hz=FREQUENCY, baud=BAUD, policy_order="alternates within successive seed pairs",
                    resets=[1, 2, 3], model="in-tree Rust two-stage classifier",
                    seeds=list(range(1, 9)), deadline_cycles=ARM_DUE, uid=chip["uid"],
                    original_flash=chip["original_flash"])
        freeze(output / "protocol.json", plan)
        signal.signal(signal.SIGTERM, interrupted)
        with board_session(output, plan["original_flash"], plan["uid"], args.lock):
            program(image, output / "program.log", plan["uid"])
            for reset in plan["resets"]:
                prefix = output / f"reset-{reset}"
                command = ("reset halt; " + uid_guard(plan["uid"])
                           + f"verify_image {tclpath(image)} {FLASH:#x} bin; resume; "
                             f"sleep {plan['delay_ms']}; halt; reg pc; mdw 0xe000ed28 4; ")
                raw = {name: prefix.with_suffix("." + name) for name in signals}
                command += "; ".join(f"dump_image {tclpath(raw[k])} {address:#x} {size}"
                                     for k, (address, size) in signals.items())
                openocd(prefix.with_suffix(".log"), command)
                freeze(prefix.with_suffix(".json"), dict(reset=reset, assets={
                    name: sha(path) for name, path in raw.items()}))
                decode(raw["witness"].read_bytes(), raw["trace"].read_bytes())
    plan = read(output / "protocol.json")
    require(plan["assets"] == assets, "Frozen firmware binding differs")
    restored, = output.glob("connection-*/restored.json")
    require(read(restored) == dict(flash_sha256=plan["original_flash"], original_reset_run=True),
            "Original firmware recovery evidence differs")
    records = {}
    for reset in plan["resets"]:
        prefix = output / f"reset-{reset}"
        raw = {name: prefix.with_suffix("." + name) for name in signals}
        require(read(prefix.with_suffix(".json")) == dict(reset=reset, assets={
            name: sha(path) for name, path in raw.items()}), "Capture hash differs")
        records[str(reset)] = decode(raw["witness"].read_bytes(), raw["trace"].read_bytes())
    summary = dict(resets=len(records), per_reset={r: view(rows) for r, rows in records.items()},
                   pooled_descriptive=view([row for rows in records.values() for row in rows]))
    freeze(output / "verified.json", dict(summary=summary, records=records))
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--build", type=Path)
    cli.add_argument("--build-receipt", type=Path)
    cli.add_argument("--board-reference", type=Path)
    cli.add_argument("--output", type=Path, required=True)
    cli.add_argument("--lock", type=Path, default=DEFAULT_LOCK)
    cli.add_argument("--replay", action="store_true")
    args = cli.parse_args()
    if not args.replay and not all((args.build, args.build_receipt, args.board_reference)):
        cli.error("capture requires the build, build receipt and board reference")
    run(args)
