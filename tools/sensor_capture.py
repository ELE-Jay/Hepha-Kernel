"""Load the recorded sensor workload into SRAM and replay it against frozen RTOS runs."""

import argparse
from itertools import product
import json
import math
from pathlib import Path
import shutil
import signal
import struct

from capture import interrupted, sram_symbol
from coordination_capture import events
from prepare_sensor_replay import fnv
from stm32f4 import (
    DEFAULT_LOCK, FLASH, board_lock, board_session, freeze, identity, openocd, program, read, read_flash,
    require, sha, tclpath, uid_guard,
)


SRAM = 0x20000000
CCM = ((0x10000000, 0x10010000),)
HEADER = struct.Struct("<13I")
MODEL = struct.Struct("<13I")
UART = struct.Struct("<3I")
MODES = {13: "history", 15: "tx-history"}
STAGE_MODES = {20: "fixed-asc-first", 21: "fixed-har-first", 22: "stage-aware"}
MODEL_OPS = {"har": [11, 13, 14, 14, 15], "asc": [12, 13, 11, 13, 14, 14, 15]}
MODEL_DEADLINE_US = {"har": 12_000, "asc": 46_000}
REFS = {"FreeRTOS": "f4-cross-v1/freertos-tflm",
        "Zephyr": "f4-zephyr-tflm-v1",
        "RT-Thread": "f4-cross-v1/rtthread-tflm",
        "ThreadX": "f4-cross-v1/threadx-tflm"}


def describe(values):
    values = sorted(values)
    n = len(values)
    return (dict(n=n, p50=values[math.ceil(n * .5) - 1], p95=values[math.ceil(n * .95) - 1])
            if values else dict(n=0))


def checked_file(path, root, manifest):
    relative = str(path.relative_to(root))
    require(manifest.get(relative) == dict(bytes=path.stat().st_size, sha256=sha(path)),
            f"Baseline file differs from the P0 archive: {relative}")
    return read(path)


def old_run(base, manifest, label, case):
    match = f"r{case['reset']}-{MODES[case['mode']]}-{case['segment']}"
    path = base / "runs" / REFS[label] / match / "verified.json"
    if label == "Zephyr" and case["segment"] == 0:
        require(not path.exists(), "Update the plan with the additional Zephyr baseline")
        return None
    row = checked_file(path, base.parent, manifest)
    raw = path.parent / row["capture"]
    require(sha(raw) == row["capture_sha256"] == manifest[str(raw.relative_to(base.parent))]["sha256"],
            f"{label} raw baseline hash differs")
    require((row["segment"], row["mode"]) == (case["segment"], case["mode"]), "Wrong baseline case")
    return row


def decode(raw, trace_bytes, case, segment, reference):
    staged = case["mode"] in STAGE_MODES
    operators_at = HEADER.size + 5 * MODEL.size + 100 * UART.size
    require(len(raw) == operators_at + (5 * 7 * 12 if staged else 0), "Wrong replay witness size")
    (magic, status, clock, group, mode, models, frames, fault, sequence, end,
     baud_word, timer_scale, trace_origin) = HEADER.unpack_from(raw)
    require((magic, status, clock, group, mode, fault, sequence, timer_scale)
            == (0x48535231, 0x444f4e45, 168_000_000, case["segment"], case["mode"], 0, case["id"], 83),
            f"Sensor run incomplete: state={status:#x}, fault/line={fault:#x}, id={sequence}")
    require(2_000_000 <= end <= 2_250_000 and baud_word == 365, "Clock, UART, or drain contract differs")
    require(models == len(segment["jobs"]) and frames == (0 if mode == 13 else 100), "Incomplete work")
    jobs = []
    for index in range(5):
        packed = MODEL.unpack_from(raw, HEADER.size + index * MODEL.size)
        if index >= models:
            require(not any(packed), "Extra model work")
            continue
        irq, chosen, start, done, kind, source, digest, mask, *scores = packed
        job = segment["jobs"][index]
        model = job["model"]
        require((kind, source, digest) == (1 if model == "har" else 2, job["source_id"], job["fnv"])
                and job["due_us"] <= irq <= chosen <= start < done <= end and mask in (1, 2, 3),
                "Model did not run the archived tensor or release plan")
        count = 5 if kind == 1 else 3
        require(scores[:count] == reference["jobs"][index]["outputs"] and not any(scores[count:]),
                f"{model} prediction differs bitwise from the archived FreeRTOS TFLM result")
        record = dict(model=model, source_id=source, due=job["due_us"], irq=irq, chosen=chosen,
                      start=start, end=done, mask=mask, outputs=scores[:count])
        if staged:
            ops = list(struct.iter_unpack("<3I", raw[
                operators_at + index*84:operators_at + (index+1)*84]))
            count = len(MODEL_OPS[model])
            require([op for op, _, _ in ops[:count]] == MODEL_OPS[model]
                    and all(start <= begin <= end <= done for _, begin, end in ops[:count])
                    and not any(any(t) for t in ops[count:]), "TFLM operator observation differs")
            record["operators"] = [list(t) for t in ops[:count]]
        jobs.append(record)
    if not staged:
        waiting = sorted(jobs, key=lambda job: job["chosen"])
        done = 0
        while waiting:
            job = waiting[0]
            eligible = {other["model"] for other in waiting if other["irq"] <= job["chosen"]}
            require(job["mask"] == int("har" in eligible) + 2 * int("asc" in eligible)
                    and job["model"] == ("har" if "har" in eligible else "asc")
                    and job["chosen"] >= done, "Historical shared-worker order differs")
            done = waiting.pop(0)["end"]
    serial = []
    for seq in range(100):
        began, left, checksum = UART.unpack_from(raw, HEADER.size + 5 * MODEL.size + seq * UART.size)
        if not frames:
            require(not (began or left or checksum), "Unexpected UART frame")
            continue
        release = (seq + 1) * 20_000
        require(release <= began < left <= end and left - began >= 1300
                and checksum == fnv(struct.pack("<III", 0x31465053, seq, release)),
                "Frame content or physical UART completion differs")
        serial.append(dict(seq=seq, due=release, start=began, wire_complete=left))
    _, trace = events(trace_bytes)
    require(segment["focus_us"] - 40_000 <= trace_origin <= segment["focus_us"] + 10,
            "Focused hardware trace did not start at the registered release")
    requires = {i+1 for i, job in enumerate(jobs)
                if segment["focus_us"] <= job["due"] < segment["focus_us"] + 40_000}
    captured = {edge["detail"] for edge in trace if edge["kind"] == ("finish" if staged else "stage_end")}
    require(requires <= captured and any(e["kind"] == "dispatch" for e in trace),
            "Focused model trace lacks actual returns or native dispatch")
    verified = dict(jobs=jobs, frames=serial, end_us=end, tx_late=sum(
        row["wire_complete"] - row["due"] > 20_000 for row in serial),
        tx_latency=describe([row["wire_complete"] - row["due"] for row in serial]),
        trace_tim2_origin_us=trace_origin, trace_count=len(trace))
    if staged:
        verified["handoffs"] = [edge for edge in trace if edge["kind"] == "handoff"]
        require(not verified["handoffs"] or mode == 22, "Fixed priority arm entered the stage policy")
        for handoff in verified["handoffs"]:
            at = trace.index(handoff)
            preceding = trace[at-1]
            require(preceding["kind"] == "stage_end" and preceding["thread"] == handoff["thread"]
                    and any(edge["kind"] == "dispatch" and edge["thread"] == handoff["detail"]
                            for edge in trace[at+1:]), "No real RTOS dispatch follows the model boundary")
    return verified


def layout(build, flash=False, ccm_stack=False):
    request = sram_symbol(build, ("HEPHA_SENSOR_REQUEST",))[:2]
    witness = sram_symbol(build, ("HEPHA_SENSOR_WITNESS",))[:2]
    trace = sram_symbol(build, ("HEPHA_COORDINATION_TRACE",), CCM + ((SRAM, 0x20020000),))[:2]
    image = (build / "workload.bin").read_bytes()
    stack, reset = struct.unpack_from("<II", image)
    code = FLASH if flash else SRAM
    allowed_stack = (0x10000000 < stack <= 0x10010000 if ccm_stack else request[0] < stack <= 0x20020000)
    require(code <= reset & ~1 < code + len(image) <= request[0] and allowed_stack
            and reset & 1 and request[1] == 16, "Invalid load image or boot vector")
    require(code + len(image) <= witness[0], "Image overlaps its capture buffer")
    return request, witness, trace, stack, reset & ~1


def acquire(out, plan, addresses, build, lock):
    signal.signal(signal.SIGTERM, interrupted)
    if plan.get("flash_load"):
        with board_session(out, plan["original_flash"], plan["uid"], lock):
            program(build / "workload.bin", out / "program.log", plan["uid"])
            collect(out, plan, addresses, build)
        return
    with board_lock(lock):
        require(identity(out / "identify.log") == plan["uid"], "STM32 UID changed")
        expected = plan["original_flash"]
        require(read_flash(out / "before.bin", plan["uid"]) == expected, "Original flash differs")
        try:
            collect(out, plan, addresses, build)
        finally:
            require(read_flash(out / "after.bin", plan["uid"]) == expected, "Flash changed during SRAM replay")
            freeze(out / "restored.json", dict(flash_sha256=expected, original_reset_run=True))


def collect(out, plan, addresses, build):
    request, witness, trace, stack, reset = addresses
    image = build / "workload.bin"
    code = FLASH if plan.get("flash_load") else SRAM
    for case in plan["cases"]:
        case_out = out / case["name"]
        case_out.mkdir()
        freeze(case_out / "request.json", case)
        captured = case_out / "load-readback.bin"
        commands = "reset halt; " + uid_guard(plan["uid"])
        if code == SRAM:
            commands += f" load_image {tclpath(image)} {code:#x} bin;"
        commands += f" dump_image {tclpath(captured)} {code:#x} {image.stat().st_size};"
        words = (0x48535251, case["segment"], case["mode"], case["id"])
        commands += "".join(f" mww {request[0] + i*4:#x} {value:#x};"
                            for i, value in enumerate(words))
        commands += (
            f" mww 0xe000ed08 {code:#x}; reg msp {stack:#x}; reg xpsr 0x01000000;"
            f" resume {reset:#x}; wait_halt 5000; reg pc; mdw 0xe000ed28 4;"
            f" dump_image {tclpath(case_out / 'witness.bin')} {witness[0]:#x} {witness[1]};"
            f" dump_image {tclpath(case_out / 'trace.bin')} {trace[0]:#x} {trace[1]}"
        )
        openocd(case_out / "openocd.log", commands)
        require(sha(captured) == plan["build"]["workload.bin"], "Firmware readback differs")
        freeze(case_out / "capture.json", {name: sha(case_out / name) for name in (
            "witness.bin", "trace.bin", captured.name)})


def run(args):
    manifest = read(args.freeze)["artifacts"]
    output = args.output.resolve()
    build = output / "build"
    if not args.replay:
        build.mkdir(parents=True, exist_ok=False)
        for name in ("workload.bin", "workload.elf", "symbols.txt"):
            shutil.copyfile(args.build / name, build / name)
        for name in ("assets.json", "recorded-inputs.json"):
            shutil.copyfile(args.prepared / name, build / name)
        chip = read(args.board_reference)
        modes = STAGE_MODES if args.stages else MODES
        cases = []
        for reset, segment in product(range(1, 4), range(2)):
            order = list(modes)
            shift = (reset + segment) % len(order)
            for mode in order[shift:] + order[:shift]:
                cases.append(dict(reset=reset, segment=segment, mode=mode,
                                  id=reset*10000 + mode*100 + segment,
                                  name=f"r{reset}-{modes[mode]}-{segment}"))
        plan = dict(cases=cases, build={p.name: sha(p) for p in build.iterdir()},
                    uid=chip["uid"], original_flash=chip["original_flash"],
                    freeze_sha256=sha(args.freeze), placement="SRAM code and HAR arena; CCM ASC arena",
                    clock_hz=168_000_000, timer_hz=1_000_000, uart="16 bytes, USART2 115200 8N1 polling")
        if args.stages:
            plan["model_deadline_us"] = MODEL_DEADLINE_US
            plan["stage_policy"] = STAGE_MODES.copy()
            require(read(build / "assets.json")["calibration"], "Missing frozen operator priors")
        if args.flash_load:
            require(not args.stages and read(build / "assets.json")["engine"] == "X-CUBE-AI",
                    "The Flash replay here is for the X-CUBE-AI fixture")
            plan.update(flash_load=True, placement="Flash executable; CCM model activations")
        freeze(output / "protocol.json", plan)
        acquire(output, plan, layout(build, args.flash_load), build, args.lock)
    plan = read(output / "protocol.json")
    require(sha(args.freeze) == plan["freeze_sha256"] and all(
        sha(build / name) == digest for name, digest in plan["build"].items()), "Acquisition bindings differ")
    proof = next(output.glob("connection-*/restored.json")) if plan.get("flash_load") else output/"restored.json"
    require(read(proof) == dict(flash_sha256=plan["original_flash"], original_reset_run=True),
            "Original firmware recovery proof differs")
    require(all(sha(proof.parent / name) == plan["original_flash"] for name in ("before.bin", "after.bin")),
            "Flash readback differs")
    segments = read(build / "recorded-inputs.json")["segments"]
    records = []
    staged_cases = "stage_policy" in plan
    for case in plan["cases"]:
        case_out = output / case["name"]
        require(read(case_out / "request.json") == case, "Registered release plan differs")
        require(all(sha(case_out / name) == digest
                    for name, digest in read(case_out / "capture.json").items()), "Capture differs")
        if plan.get("flash_load"):
            tag = f"r{case['reset']}-{MODES[case['mode']]}-{case['segment']}"
            receipt = args.baseline / "runs/f4-cross-v1/rtthread-st" / tag / "verified.json"
            reference = checked_file(receipt, args.baseline.parent, manifest)
            require(sha(receipt.parent / reference["capture"]) == reference["capture_sha256"],
                    "Archived X-CUBE-AI output evidence differs")
            references = {}
        elif staged_cases:
            reference = old_run(args.baseline, manifest, "FreeRTOS", dict(case, mode=15))
            references = {}
        else:
            references = {os: value for os in REFS
                          for value in [old_run(args.baseline, manifest, os, case)] if value is not None}
            reference = references["FreeRTOS"]
        observations = decode((case_out / "witness.bin").read_bytes(),
                              (case_out / "trace.bin").read_bytes(), case, segments[case["segment"]],
                              reference)
        freeze(case_out / "verified.json", observations)
        if staged_cases:
            records.append(dict(case=case, data=observations))
            continue
        for os, result in dict(references, Hepha=observations).items():
            records.append(dict(case=case["name"], reset=case["reset"], mode=case["mode"],
                                segment=case["segment"], os=os, tx_late=result["tx_late"],
                                tx_latency=result["tx_latency"], jobs=result["jobs"]))
    if staged_cases:
        summary = {}
        require(plan["model_deadline_us"] == MODEL_DEADLINE_US, "The frozen deadlines differ")
        for mode, label in STAGE_MODES.items():
            runs = [r["data"] for r in records if r["case"]["mode"] == mode]
            def is_late(job):
                return job["end"] - job["due"] > MODEL_DEADLINE_US[job["model"]]
            summary[label] = dict(runs=len(runs), handoffs=sum(len(r["handoffs"]) for r in runs),
                                  all_on_time=sum(not r["tx_late"] and not any(map(is_late, r["jobs"]))
                                                  for r in runs),
                                  har_late=sum(is_late(j) for r in runs for j in r["jobs"] if j["model"] == "har"),
                                  asc_late=sum(is_late(j) for r in runs for j in r["jobs"] if j["model"] == "asc"),
                                  tx_late=sum(r["tx_late"] for r in runs))
        freeze(output / "comparison.json", dict(protocol_sha256=sha(output / "protocol.json"),
                                                 summary=summary, cases=records))
        print(json.dumps(summary, indent=2))
        return
    summary = {}
    for os in sorted({row["os"] for row in records}):
        common = [row for row in records if row["os"] == os and row["segment"] == 1 and row["mode"] == 15]
        summary[os] = dict(
            resets=len(common), uart_frames=sum(row["tx_latency"]["n"] for row in common),
            uart_late=sum(row["tx_late"] for row in common),
            uart_reset_p50_us=[row["tx_latency"]["p50"] for row in common],
            **{model: describe([job["end"] - job["due"] for row in common
                                for job in row["jobs"] if job["model"] == model])
               for model in ("har", "asc")},
        )
    details = dict(protocol_sha256=sha(output / "protocol.json"), summary=summary, cases=records)
    if plan.get("flash_load"):
        details["scope"] = "Flash X-CUBE-AI execution, with output verification against frozen SRAM runs"
    freeze(output / "comparison.json", details)
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--output", type=Path, required=True)
    cli.add_argument("--freeze", type=Path, required=True)
    cli.add_argument("--baseline", type=Path, required=True)
    cli.add_argument("--build", type=Path)
    cli.add_argument("--prepared", type=Path)
    cli.add_argument("--board-reference", type=Path)
    cli.add_argument("--lock", type=Path, default=DEFAULT_LOCK)
    cli.add_argument("--replay", action="store_true")
    cli.add_argument("--stages", action="store_true")
    cli.add_argument("--flash-load", action="store_true")
    args = cli.parse_args()
    if not args.replay and not all((args.build, args.prepared, args.board_reference)):
        cli.error("capture requires the mapped build, prepared inputs and board reference")
    run(args)
