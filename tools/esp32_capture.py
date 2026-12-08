"""Capture or replay Hepha and FreeRTOS ESP32 firmware."""

import argparse
import fcntl
import gzip
import json
import os
from pathlib import Path
import re
import shutil
import signal
from statistics import median
import subprocess
import sys
import tempfile
import time

from capture import classify, refine
from phase3_esp_batch import verify_batch
from stm32f4 import freeze, read, require, sha
from tinyml_capture import oracle

SIZE = 4 * 1024 * 1024
CYCLES_PER_US = 240
SEEDS = 8
RUNS = 4 * SEEDS
IMAGES = ("bootloader.bin", "partitions.bin", "application.bin", "hepha-esp32.elf")
PREFIX = b"HEPHA ESP32 "
SWEEP_MODELS = (1, 1, 2, 2, 3, 2, 3)
SWEEP_OS_TASKS = (1, 2, 1, 2, 2, 2, 2)
MIGRATION_MODES = ("fixed-pro", "fixed-app", "dynamic")
SWEEP_INPUTS = {
    "image": ("mnist-weights.bin", "mnist-exit-head.bin", "phase2-images.bin", "phase2-margin.bin"),
    "speech": ("speech-parameters.bin", "speech-inputs.bin", "speech-margin.bin"),
}


def commands(args, log, *command, baud=None):
    addr = [sys.executable, "-m", "esptool", "--chip", "esp32",
            "--port", str(args.port), "--baud", str(baud or args.flash_baud), "--after", "hard_reset"]
    with log.open("xb") as file:
        subprocess.run([*addr, *command], stdout=file, stderr=subprocess.STDOUT,
                       check=True, timeout=480)


def identify(args, path):
    commands(args, path, "read_mac", baud=115200)
    matches = re.findall(r"(?im)^MAC: ([0-9a-f:]{17})\s*$", path.read_text())
    require(matches and set(matches) == {args.mac.lower()}, "ESP32 MAC differs from the authorized board")


def save_original(raw, backup):
    require(raw.stat().st_size == SIZE, "Incomplete flash snapshot")
    checksum = sha(raw)
    with raw.open("rb") as image, backup.open("xb") as dest:
        with gzip.GzipFile(fileobj=dest, mode="wb", mtime=0) as frozen:
            shutil.copyfileobj(image, frozen)
        dest.flush()
        os.fsync(dest.fileno())
    require(gzip.decompress(backup.read_bytes()) == raw.read_bytes(),
            "Persistent flash snapshot failed verification")
    return checksum


def backup_flash(args, original):
    backup = args.output / "original.bin.gz"
    if args.reuse_backup is None:
        commands(args, args.output / "backup.log", "read_flash", "0", str(SIZE), str(original))
        return save_original(original, backup)
    prior = read(args.reuse_backup / "protocol.json")
    proof = read(args.reuse_backup / "restored.json")
    source = args.reuse_backup / "original.bin.gz"
    raw = gzip.decompress(source.read_bytes())
    require(len(raw) == SIZE and prior["mac"] == args.mac
            and prior["original_sha256"] == proof["flash_sha256"], "Prior backup binding differs")
    original.write_bytes(raw)
    checksum = sha(original)
    require(checksum == proof["flash_sha256"], "Prior ESP32 backup digest differs")
    commands(args, args.output / "backup-verify.log", "verify_flash", "0", str(original))
    os.link(source, backup)
    return checksum


def command_frame(trial, sweep=False):
    threshold = 24 if trial % 2 == 0 else 40
    return b"".join(f"RX{trial}{threshold + i*2}!\r\n".encode()
                    for i in range(3 if sweep and trial == 5 else 1))


def capture(port, output, pipeline_rx=False, sweep=False, migrate=False, batch=False,
            endurance=False, only_w7=False):
    import serial

    device = serial.Serial(port=None, baudrate=115200, timeout=0.10)
    device.port = str(port)
    device.dtr = False
    device.rts = False
    device.open()
    try:
        device.rts = True
        time.sleep(0.15)
        device.reset_input_buffer()
        device.rts = False
        deadline = time.monotonic() + (2100 if endurance else 180 if batch else 18)
        end = b""
        requests = 0
        with output.open("xb") as file:
            while time.monotonic() < deadline:
                block = device.readline() if pipeline_rx else device.read(1024)
                file.write(block)
                if pipeline_rx and block.startswith(PREFIX + b"REQUEST "):
                    trial = int(block[len(PREFIX) + 8:].strip())
                    valid = (trial == (6 if only_w7 else requests % len(SWEEP_MODELS)) if batch
                             else trial == requests < (6 if migrate else len(SWEEP_MODELS) if sweep else 8))
                    require(valid,
                            "Unregistered serial input request")
                    device.write(command_frame(trial, sweep or batch))
                    requests += 1
                end = (end + block)[-2048:]
                done = b"BATCH-DONE " if batch else b"DONE "
                if PREFIX + done in end or PREFIX + b"FAIL" in end:
                    break
    finally:
        device.close()


def interrupt(signum, _frame):
    raise KeyboardInterrupt(f"ESP32 capture interrupted by signal {signum}")


def verify_uart(path):
    records = []
    frames = []
    headers = []
    for line in path.read_bytes().splitlines():
        if line.startswith(b"FRM"):
            frames.append(line)
        if line.startswith(PREFIX + b"JOB "):
            records.append(tuple(map(int, line[len(PREFIX) + 4:].split())))
        elif line.startswith(PREFIX):
            headers.append(line[len(PREFIX):])
    require(headers == [b"BEGIN 240000000 1 1000", b"ISOLATION 4095", b"DONE 32"],
            "ESP32 startup, isolation or completion signal differs")
    require(len(records) == RUNS and len(frames) == RUNS, "ESP32 records or physical UART frames missing")
    rows = []
    for round_id, (record, frame) in enumerate(zip(records, frames)):
        index, start, checkpoint, end, first, tail, remaining, handoff, tx, tc, irqs = record
        mode = round_id // SEEDS
        seed = round_id % SEEDS + 1
        expected = classify(seed)
        follow_up = expected & 0x7fffffff < 2000
        require(index == round_id and irqs == index + 1, "ESP32 round or IRQ count differs")
        require(frame == f"FRM{mode}{seed}{mode ^ seed:x}".encode(), "Physical UART frame differs")
        require(first == expected and tail == (refine(seed) if follow_up else 0),
                "ESP32 model output differs from the reference")
        require(0 < start < checkpoint < end and 670 * CYCLES_PER_US <= tc - tx,
                "ESP32 cycle ordering differs")
        peer_due, report_due = (1000, 6000) if mode < 2 else (10000, 1500000)
        expected_handoff = False
        if mode % 2 and follow_up:
            require(remaining == ((checkpoint - start + CYCLES_PER_US - 1) // CYCLES_PER_US) * 64,
                    "ESP32 report CPU estimate differs")
            now = checkpoint // CYCLES_PER_US
            peer_wire = now + 30 + 695
            overlap = max(peer_wire, now + 30 + remaining)
            later = now + remaining + 30 + 695
            expected_handoff = (remaining > 0 and peer_wire <= peer_due and overlap <= report_due
                                and (later > peer_due or overlap < later))
        else:
            require(remaining == 0, "Fixed or short job acquired an unexpected estimate")
        require(handoff == int(expected_handoff), "ESP32 handoff differs from the released-checkpoint oracle")
        require(checkpoint <= tx < end if handoff else end <= tx, "ESP32 elapsed trace did not follow dispatch")
        on_time = tc <= peer_due * CYCLES_PER_US and end <= report_due * CYCLES_PER_US
        rows.append(dict(mode=mode, seed=seed, first=first, tail=tail, handoff=bool(handoff),
                         inference_cycle=start, checkpoint_cycle=checkpoint, prediction_cycle=end,
                         send_cycle=tx, transmit_complete_cycle=tc, joint_on_time=on_time))
    return rows


def verify_tinyml(path, expected):
    lines = path.read_bytes().splitlines()
    rows = []
    frames = [line for line in lines if line.startswith(b"TM") and line.endswith(b"!")]
    cases = [tuple(map(int, line[len(PREFIX) + 5:].split()))
             for line in lines if line.startswith(PREFIX + b"CASE ")]
    headers = [line[len(PREFIX):] for line in lines
               if line.startswith(PREFIX) and not line.startswith(PREFIX + b"CASE ")]
    require(headers == [b"TINYML 240000000 1 1000", b"DONE 44"], "ESP32 TinyML run did not finish")
    require(len(cases) == len(frames) == 44, "Missing ESP32 model outputs or UART frames")
    for kind, (model, entries) in enumerate(expected.items()):
        for index, gold in enumerate(entries):
            slot, label, digest, margin, started, ended, tx, tc, irq = cases[len(rows)]
            require(slot == len(rows) and (label, digest, margin) == gold,
                    f"ESP32 {model} case {index} differs from the archived engine")
            frame = f"TM{kind}{index:02d}!".encode()
            require(0 < irq <= 44 and frames[irq - 1] == frame, "Wrong ESP32 TinyML UART frame")
            require(0 < started < ended <= tx and 670 * CYCLES_PER_US <= tc - tx,
                    "Invalid ESP32 TinyML compute or UART timestamps")
            rows.append(dict(model=model, case=index, label=label, digest=digest, margin=margin,
                             start=started, end=ended, send=tx, wire_complete=tc, interrupt=irq))
    by_wire = sorted(rows, key=lambda row: row["interrupt"])
    require([row["interrupt"] for row in by_wire] == list(range(1, 45))
            and all(a["wire_complete"] <= b["send"] for a, b in zip(by_wire, by_wire[1:])),
            "ESP32 TinyML UART trace was inconsistent")
    require(any(first["model"] != second["model"] for first, second in zip(by_wire, by_wire[1:])),
            "Both acoustic and visual jobs must be observed")
    return rows


def verify_smp(path, expected, freertos=False):
    events, rows = [], []
    frames, header, footer = [], None, None
    for line in path.read_bytes().splitlines():
        prefix = b"FREERTOS " if freertos else b"SMP "
        if line.startswith(PREFIX + prefix):
            require(header is None, "Multiple ESP32 startup receipts")
            header = tuple(map(int, line[len(PREFIX) + len(prefix):].split()))
        elif line.startswith(PREFIX + b"PAIR "):
            rows.append(tuple(map(int, line[len(PREFIX) + 5:].split())))
        elif line.startswith(PREFIX + b"SWITCH "):
            events.append(tuple(map(int, line[len(PREFIX) + 7:].split())))
        elif line.startswith(PREFIX + b"DONE "):
            footer = line[len(PREFIX):]
        elif line.startswith(b"SM") and line.endswith(b"TX!"):
            frames.append(line)
        elif line.startswith(PREFIX + b"FAIL"):
            raise ValueError(line.decode(errors="replace"))
    if freertos:
        require(header == (240_000_000, 1000, 8), "FreeRTOS startup configuration differs")
    else:
        require(header and header[:2] == (240_000_000, 1000)
                and header[2] > 0 and header[3] > 0 and header[4:] == (len(events), 0),
                "Dual-core tick, cross-core wakeup or trace header differs")
    require(footer == b"DONE 8" and len(rows) == 8 and len(frames) == 8, "Truncated SMP replay")
    require(all(core in (0, 1) and kind in (1, 2) and 0 <= task < 8
                for _, core, kind, task in events)
            and all(a[0] <= b[0] for a, b in zip(events, events[1:])), "Invalid native switch trace")
    schedules = {core: [(t, slot) for t, c, kind, slot in events if c == core and kind == 1]
                 for core in (0, 1)}
    models = list(expected.values())
    results = []
    for i, row in enumerate(rows):
        (trial, origin, core, vs, ve, vl, vd, vm, ss, se, sl, sd, sm, ts, tc) = row[:15]
        require(trial == i and core == (i ^ (i // 2)) & 1
                and frames[i] == f"SM{i}TX!".encode(), "SMP trial identity or physical UART differs")
        require((vl, vd, vm) == models[0][i // 2] and (sl, sd, sm) == models[1][i // 2],
                "SMP model output differs from the frozen engine oracle")
        require(origin <= min(vs, ss, ts) and vs < ve and ss < se and tc-ts >= 670,
                "Invalid shared timer or UART completion")

        def occupied(which, thread, start, finish):
            schedule = schedules[which]
            return [(max(t, start), min(end, finish))
                    for (t, task), (end, _) in zip(schedule, schedule[1:] + [(finish, None)])
                    if task == thread and t < finish and start < end]

        if freertos:
            require(row[15:] == (0, core), "FreeRTOS tasks ran outside the registered affinity")
            overlap = None
        else:
            visual = occupied(0, 2, vs, ve)
            sound = occupied(core, 0 if core else 3, ss, se)
            overlap = sum(max(0, min(v1, a1)-max(v0, a0))
                          for v0, v1 in visual for a0, a1 in sound)
            require(visual and sound and ((overlap > 0) == bool(core)),
                    "Trace did not show the registered affinity and overlap")
        results.append(dict(trial=i, model_input=i//2, cores_for_workload=core + 1,
                            start=origin, visual_start=vs, visual_end=ve,
                            sound_start=ss, sound_end=se, tx_start=ts, wire_complete=tc,
                            simultaneous_model_us=overlap, completion_us=max(ve, se, tc)-origin))
    evidence = (dict(observation="model start/end, task core, and UART endpoint") if freertos
                else dict(pro_ipis=header[2], app_ipis=header[3], switch_events=len(events),
                          events=[list(e) for e in events]))
    return results, evidence


def sweep_oracles(image, speech):
    expected, checksums = {}, {}
    for kind, path in (("image", image), ("speech", speech)):
        assets = read(path / "assets.json")
        names = (*SWEEP_INPUTS[kind], "oracle.json")
        require(all(sha(path / name) == assets[name] for name in names),
                f"Frozen {kind} fixture differs")
        checksums[kind] = dict(assets=sha(path / "assets.json"),
                               files={name: assets[name] for name in names})
        expected[kind] = read(path / "oracle.json")["records"]
    return expected, checksums


def verify_pipeline(path, expected, pipeline_rx=False, freertos=False, sweep=False, migrate=False, holdout=False,
                    speech_burst=False):
    header, footer = None, None
    flows, trace, frames = [], [], []
    receive, moves, tx_cores, units, burst = {}, {}, {}, {}, {}
    if migrate:
        startup = b"MIGRATE "
    elif sweep:
        startup = b"FREERTOS-PHASE2 " if freertos else b"PHASE2 "
    else:
        startup = b"FREERTOS-FLOW " if freertos else b"PIPELINE "
    models = (3,) * 6 if migrate else SWEEP_MODELS if sweep else tuple(2 + ((t ^ t//2) & 1) for t in range(8))
    jobs = sum(models)
    for line in path.read_bytes().splitlines():
        if line.startswith(PREFIX + startup):
            require(header is None, "Duplicate pipeline startup record")
            header = tuple(map(int, line[len(PREFIX) + len(startup):].split()))
        elif line.startswith(PREFIX + b"FLOW "):
            flows.append(tuple(map(int, line[len(PREFIX) + 5:].split())))
        elif line.startswith(PREFIX + b"RX "):
            trial, at = map(int, line[len(PREFIX) + 3:].split())
            require(trial not in receive, "Duplicate UART receive evidence")
            receive[trial] = at
        elif line.startswith(PREFIX + b"SWITCH "):
            trace.append(tuple(map(int, line[len(PREFIX) + 7:].split())))
        elif migrate and line.startswith(PREFIX + b"MOVE "):
            trial, flight, released = map(int, line[len(PREFIX) + 5:].split())
            require(trial not in moves, "Duplicate migration witness")
            moves[trial] = (flight, released)
        elif speech_burst and line.startswith(PREFIX + b"SPEECH-BURST "):
            trial, count, digest = map(int, line[len(PREFIX)+13:].split())
            require(trial not in burst, "Duplicate speech burst")
            burst[trial] = (count, digest)
        elif holdout and line.startswith(PREFIX + b"MOVE-UNIT "):
            trial, unit = map(int, line[len(PREFIX) + 10:].split())
            require(trial not in units and 0 <= unit < 23, "Invalid committed unit")
            units[trial] = unit
        elif migrate and line.startswith(PREFIX + b"TXCORE "):
            trial, model, core = map(int, line[len(PREFIX) + 7:].split())
            require((trial, model) not in tx_cores and core in (0, 1), "Invalid UART core witness")
            tx_cores[trial, model] = core
        elif line.startswith(PREFIX + b"DONE "):
            footer = line[len(PREFIX):]
        elif len(line) == 6 and line.startswith(b"P") and line.endswith(b"!"):
            frames.append(line)
        elif line.startswith(PREFIX + b"FAIL"):
            raise ValueError(line.decode(errors="replace"))
    if freertos:
        valid_header = header == (240_000_000, 1000, jobs) and not trace
    else:
        valid_header = (header and len(header) == 6 and header[:2] == (240_000_000, 1000)
                        and min(header[2:4]) > 0 and header[4:] == (len(trace), 0))
    require(valid_header and footer == f"DONE {jobs}".encode()
            and len(flows) == len(frames) == jobs, "Pipeline evidence is incomplete")
    require(set(receive) == (set(range(len(models))) if pipeline_rx else set()),
            "Wrong number of UART RX commands")
    expected_jobs = [(trial, j) for trial, count in enumerate(models) for j in range(count)]
    if migrate:
        require(set(moves) == set(range(len(models))) and set(tx_cores) == set(expected_jobs),
                "Missing migration or UART worker witnesses")
    if speech_burst:
        reference = 2_166_136_261
        for i in range(64):
            for value in expected["speech"][(13+i)%24]["full"]:
                reference = ((reference ^ value)*16_777_619) & 0xffffffff
        require(burst == {trial: (64, reference) for trial in (3, 4, 5)},
                "Late-target speech outputs or offered jobs differ")
    inputs = list(expected.values())
    results = []
    require([(line[0], line[1]) for line in flows] == expected_jobs, "Missing or duplicate pipeline job")
    for row in flows:
        trial, model, release, began, end, label, digest, margin, core, decision, control, tx, tc, seq = row
        bank = int(model == 1)
        expected_core, began_core = bank, bank
        if migrate:
            phase = trial // 3
            mode = MIGRATION_MODES[(trial + phase) % 3]
            flight, a_release = moves[trial]
            require((not flight or mode == "dynamic") and release <= a_release,
                    "Unexpected migration or camera release time")
            if model == 0:
                offset = a_release - release
                phase_ok = ((125_000 <= offset < 130_000 if phase else offset < 4_000) if holdout
                            else (offset >= 89_000 if phase else offset < 1000))
                require(a_release <= began and phase_ok, "Camera A release phase differs")
            elif model == 2:
                began_core = int(mode == "fixed-app")
                expected_core = int(began_core or bool(flight))
        if sweep or migrate:
            index = [8, 13][phase] if holdout else phase if migrate else trial
            sample = expected["speech" if bank else "image"][index + int(model == 2)]
            early = sample["eligible"] and (model == 0 or model == 1 and trial != 6
                                             and not (holdout and phase))
            prediction = tuple(sample["early" if early else "full"])
            require(label == sample["label"], "Sweep result failed label verification")
        else:
            index = trial // 2 + int(model == 2)
            prediction = inputs[bank][index]
        require((label, digest, margin) == prediction and core == expected_core,
                "Pipeline output or physical core differs")
        threshold = int(command_frame(trial, sweep)[-5:-3]) if pipeline_rx else 32
        require(decision == label | (128 if margin < threshold else 0)
                and 1 <= seq <= len(frames) and frames[seq-1] == f"P{trial}{model}{decision:02x}!".encode()
                and release <= began < end <= control <= tx < tc and tc-tx >= 670,
                "Pipeline dependency or physical UART frame does not match")
        results.append(dict(trial=trial, model=model, core=core, release=release, inference_start=began,
                            inference_end=end, control=control, tx_start=tx, wire_complete=tc,
                            sequence=seq, models=models[trial]))
        if pipeline_rx:
            require(release < receive[trial] <= control, "UART packet was not consumed before the decision")
            results[-1]["rx_read_complete" if freertos and not sweep else "rx_irq"] = receive[trial]
        if sweep or migrate:
            deadline = {0: 175_000, 1: 40_000}.get(model, 350_000) if trial == 6 else 350_000
            if trial == 6 and model == 2:
                require(began - release >= 11_000, "Delayed camera started before its release")
            results[-1].update(workload=f"W{trial+1}", os_tasks=2 if migrate else SWEEP_OS_TASKS[trial],
                               early_exit=early, model_on_time=end-release <= deadline,
                               uart_on_time=tc-max(end, receive[trial]) <= 20_000,
                               uart_response_us=tc-max(end, receive[trial]))
        if migrate:
            if holdout:
                require(bool(units[trial]) == bool(flight), "The migration unit lacks a transfer")
                results[-1]["move_unit"] = units[trial] if model == 2 else 0
            results[-1].update(policy=mode, phase="staggered" if phase else "simultaneous",
                               model_start_core=began_core, uart_core=tx_cores[trial, model],
                               camera_a_release=a_release,
                               migration_us=flight-1 if model == 2 and flight else None)
    sent = sorted(results, key=lambda r: r["sequence"])
    require([r["sequence"] for r in sent] == list(range(1, jobs+1)) and all(
        a["wire_complete"] <= b["tx_start"] for a, b in zip(sent, sent[1:])),
        "Pipeline UART transmissions overlap or have inconsistent sequence numbers")
    if freertos:
        rx = "RX FIFO threshold IRQ" if sweep else "RX read completion"
        return results, dict(observation=f"model start/end, task core, {rx} and UART endpoint")
    require(all(a[0] <= b[0] for a, b in zip(trace, trace[1:])), "Mixed pipeline trace is unordered")
    for r in results:
        began_core = r.get("model_start_core", r["core"])
        slot = 0 if r["model"] == 1 else 3 if r["model"] == 0 else 1 if began_core else 4
        actual = [thread for t, cpu, event, thread in trace
                  if event == 1 and cpu == began_core and t <= r["inference_start"]]
        require(actual and actual[-1] == slot, "Native inference dispatch differs")
        if sweep or migrate:
            exits = [t for t, cpu, event, thread in trace if event == 3 and cpu == r["core"]
                     and thread == slot and r["inference_start"] <= t <= r["inference_end"]]
            tx = [thread for t, cpu, event, thread in trace
                  if event == 1 and cpu == r.get("uart_core", 0) and t <= r["tx_start"]]
            require(len(exits) == int(r["early_exit"])
                    and tx and tx[-1] == (1 if r["os_tasks"] == 1 else 2),
                    "Exit or UART dispatch trace disagrees with the workload")
        if migrate and r["model"] == 2:
            stages = [(t, cpu, kind, thread) for t, cpu, kind, thread in trace
                      if kind in (4, 5) and r["inference_start"] <= t <= r["inference_end"]]
            if r["migration_us"] is None:
                require(not stages, "Unexpected checkpoint transfer trace")
            else:
                require([stage[1:] for stage in stages] == [(0, 4, 4), (1, 5, 1)]
                        and 0 <= stages[1][0]-stages[0][0] <= r["migration_us"] + 2
                        and any(stages[0][0] <= t <= stages[1][0] and cpu == 1 and kind == 1 and thread == 1
                                for t, cpu, kind, thread in trace), "No exclusive cross-core continuation")
                r["suspended_at_us"], r["resumed_at_us"] = stages[0][0], stages[1][0]
    return results, dict(pro_ipis=header[2], app_ipis=header[3], events=[list(e) for e in trace])


def verify_run(raw, expected, smp=False, freertos=False, pipeline=False, pipeline_rx=False,
               sweep=False, migrate=False, holdout=False, speech_burst=False):
    if pipeline:
        return verify_pipeline(raw, expected, pipeline_rx, freertos, sweep, migrate, holdout, speech_burst)
    if smp:
        return verify_smp(raw, expected, freertos)
    return (verify_tinyml(raw, expected) if expected else verify_uart(raw)), None


def replay(build, output, expected, oracle_hashes):
    plan = read(output / "protocol.json")
    for name in IMAGES:
        require(sha(build / name) == plan["images"][name], f"Firmware hash differs: {name}")
    proof = read(output / "restored.json")
    require(proof["flash_sha256"] == plan["original_sha256"], "ESP32 recovery proof differs")
    require(plan.get("oracle_sha256") == oracle_hashes, "ESP32 model oracle binding differs")
    if plan.get("phase3_batch"):
        datasets = []
        for reset in range(1, plan["resets"]+1):
            raw = output / f"reset-{reset}.uart"
            require(sha(raw) == read(raw.with_suffix(".json"))["sha256"], "Batch trace digest differs")
            datasets.append(verify_batch(raw, expected, plan.get("freertos", False), plan["endurance"],
                                         plan.get("phase3_native_handoff", False),
                                         plan.get("phase3_overload", False), plan.get("phase3_w7", False),
                                         plan.get("phase3_runtime", not plan.get("freertos", False)
                                                  and plan.get("phase3_w7", False))))
        totals = {}
        clocks = {case: ("window_us", "model_us", "rx_irq_to_wire_us", "uart_service_us")
                  for case in datasets[0]["workloads"]}
        for case, metrics in clocks.items():
            trials = [d["workloads"][case] for d in datasets]
            counts = ("windows", "released", "admitted", "rejected", "failed", "cancelled", "model_late",
                      "uart_late", "early", "incorrect", "effective", "joint_on_time", "joint_on_time_correct",
                      "migrations")
            totals[case] = {key: sum(t[key] for t in trials) for key in counts}
            totals[case]["median_reset_us"] = {key: {q: median(t[key][q] for t in trials)
                for q in ("p50", "p95", "maximum")} for key in metrics}
        result = dict(resets=plan["resets"], native=plan.get("freertos", False), endurance=plan["endurance"],
                      total_elapsed_us=sum(d["elapsed_us"] for d in datasets), workloads=totals)
        freeze(output / "verified.json", dict(summary=result, per_reset=datasets))
        print(json.dumps(result, indent=2))
        return
    rows = []
    traces = {}
    for reset in range(1, plan["resets"] + 1):
        raw = output / f"reset-{reset}.uart"
        require(sha(raw) == read(raw.with_suffix(".json"))["sha256"], "ESP32 serial capture hash differs")
        verified, trace = verify_run(raw, expected, plan.get("smp", False), plan.get("freertos", False),
                                     plan.get("pipeline", False), plan.get("pipeline_rx", False),
                                     plan.get("phase2_sweep", False), plan.get("phase2_migrate", False),
                                     plan.get("phase3_placement_holdout", False),
                                     plan.get("phase3_late_target", False))
        rows.extend(dict(row, reset=reset) for row in verified)
        if trace is not None:
            traces[str(reset)] = trace
    result = dict(resets=plan["resets"], core="PRO", cpu_hz=240_000_000)
    if plan.get("phase2_migrate"):
        groups = {}
        for phase in ("simultaneous", "staggered"):
            groups[phase] = {}
            for mode in MIGRATION_MODES:
                windows = [[r for r in rows if r["reset"] == reset and r["phase"] == phase and r["policy"] == mode]
                           for reset in range(1, plan["resets"]+1)]
                moved = [r["migration_us"] for w in windows for r in w if r["migration_us"] is not None]
                groups[phase][mode] = dict(windows=len(windows), migrations=len(moved), migration_us=moved,
                    app_uart_frames=sum(r["uart_core"] for w in windows for r in w),
                    joint_on_time=sum(all(r["model_on_time"] and r["uart_on_time"] for r in w) for w in windows),
                    median_completion_us=median(max(r["wire_complete"]-r["release"] for r in w) for w in windows))
        result = dict(resets=plan["resets"], clock_hz=240_000_000, frames=len(rows), phases=groups)
        if plan.get("phase3_placement_holdout"):
            result["move_units"] = [r["move_unit"] for r in rows if r["move_unit"]]
        if plan.get("phase3_late_target"):
            result["additional_speech_jobs"] = 64*3*plan["resets"]
        freeze(output / "dispatch-traces.json", traces)
    elif plan.get("phase2_sweep"):
        groups = {}
        for trial, models in enumerate(SWEEP_MODELS):
            windows = [[r for r in rows if r["trial"] == trial and r["reset"] == reset]
                       for reset in range(1, plan["resets"]+1)]
            groups[f"W{trial+1}"] = dict(models=models, os_tasks=SWEEP_OS_TASKS[trial],
                windows=len(windows), early_exits=sum(r["early_exit"] for w in windows for r in w),
                joint_on_time=sum(all(r["model_on_time"] and r["uart_on_time"] for r in w) for w in windows),
                median_completion_us=median(max(r["wire_complete"]-r["release"] for r in w) for w in windows),
                median_uart_response_us=median(r["uart_response_us"] for w in windows for r in w))
        result = dict(resets=plan["resets"], clock_hz=240_000_000, frames=len(rows), workloads=groups)
        freeze(output / "dispatch-traces.json", traces)
    elif plan.get("pipeline"):
        cases = {}
        for row in rows:
            key = (row["reset"], row["trial"], row["models"])
            cases[key] = max(cases.get(key, 0), row["wire_complete"] - row["release"])
        result = dict(resets=plan["resets"], clock_hz=240_000_000, arms={
            str(models): dict(windows=sum(m == models for _, _, m in cases),
                median_completion_us=median(value for (_, _, m), value in cases.items() if m == models))
            for models in (2, 3)})
        freeze(output / "dispatch-traces.json", traces)
    elif traces:
        result = dict(resets=plan["resets"], clock_hz=240_000_000, arms={})
        for cores in (1, 2):
            group = [row for row in rows if row["cores_for_workload"] == cores]
            result["arms"][str(cores)] = dict(windows=len(group),
                median_completion_us=median(row["completion_us"] for row in group))
            if not plan.get("freertos"):
                result["arms"][str(cores)]["median_model_overlap_us"] = median(
                    row["simultaneous_model_us"] for row in group)
        freeze(output / "dispatch-traces.json", traces)
    elif expected:
        result.update(correct=len(rows), model_cases_per_reset={k: len(v) for k, v in expected.items()})
    else:
        summary = {}
        for mode, name in enumerate(("native-fixed", "native-meldrt", "wasm-fixed", "wasm-meldrt")):
            group = [row for row in rows if row["mode"] == mode]
            summary[name] = dict(jobs=len(group), handoffs=sum(r["handoff"] for r in group),
                                 joint_on_time=sum(r["joint_on_time"] for r in group))
        result.update(isolation_checks=12, modes=summary)
    freeze(output / "verified.json", dict(summary=result, records=rows))
    print(json.dumps(result, indent=2))


def run(args):
    args.phase2_sweep = args.phase2_sweep or args.phase2_native
    args.phase3_placement_holdout = args.phase3_placement_holdout or args.phase3_late_target
    args.phase2_migrate = args.phase2_migrate or args.phase3_placement_holdout
    runtime = args.phase3_runtime_endurance or args.phase3_w7
    args.phase3_endurance = args.phase3_endurance or args.phase3_runtime_endurance
    args.phase3_w7 = args.phase3_w7 or args.phase3_native_w7
    args.phase3_native = args.phase3_native or args.phase3_native_handoff or args.phase3_native_w7
    batch = (args.phase3_batch or args.phase3_native or args.phase3_endurance
             or args.phase3_overload or args.phase3_w7)
    if args.phase2_sweep or args.phase2_migrate or batch:
        require(args.phase2_images and args.phase2_speech, "Sweep requires both verified fixture sets")
        expected, oracle_hashes = sweep_oracles(args.phase2_images, args.phase2_speech)
    else:
        expected, oracle_hashes = oracle(args.tinyml_oracles) if args.tinyml_oracles else (None, None)
    if args.replay:
        replay(args.build, args.output, expected, oracle_hashes)
        return
    smp = args.smp or args.freertos_smp
    pipeline_rx = args.pipeline_rx or args.pipeline_freertos or args.phase2_sweep or args.phase2_migrate or batch
    pipeline = args.pipeline or pipeline_rx
    freertos = args.freertos_smp or args.pipeline_freertos or args.phase2_native or args.phase3_native
    require(not (smp or pipeline) or expected, "A multicore run requires the original model oracles")
    images = {name: sha(args.build / name) for name in IMAGES}
    args.output.mkdir(parents=True, exist_ok=False)
    signal.signal(signal.SIGTERM, interrupt)
    with args.lock.open("a") as lock, tempfile.TemporaryDirectory(prefix="hepha-flash-") as tmp:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        identify(args, args.output / "identify.log")
        original = Path(tmp) / "before.bin"
        checksum = backup_flash(args, original)
        plan = dict(mac=args.mac, original_sha256=checksum,
                    images=images, resets=args.resets, flash_baud=args.flash_baud)
        if oracle_hashes:
            plan["oracle_sha256"] = oracle_hashes
        if smp:
            plan["smp"] = True
        if freertos:
            plan["freertos"] = True
        if pipeline:
            plan["pipeline"] = True
        if pipeline_rx:
            plan.update(pipeline_rx=True, rx_commands_hex=[command_frame(i, args.phase2_sweep or batch).hex()
                for i in ([6] if args.phase3_w7 else
                          range(6 if args.phase2_migrate else len(SWEEP_MODELS) if args.phase2_sweep or batch else 8))])
        if args.phase2_sweep:
            plan["phase2_sweep"] = True
        if args.phase2_migrate:
            plan["phase2_migrate"] = True
        if args.phase3_placement_holdout:
            plan.update(phase3_placement_holdout=True, image_indices=[8, 13], a_offset_us=[0, 125_000],
                        audio_offset_us=[0, 24_000], late_policy="continue-late")
        if args.phase3_late_target:
            plan.update(phase3_late_target=True, background_speech_jobs_in_staggered_window=64)
        if args.phase3_native_handoff:
            plan["phase3_native_handoff"] = True
        if args.phase3_w7:
            plan["phase3_w7"] = True
        if runtime:
            plan["phase3_runtime"] = True
        if args.phase3_overload:
            plan.update(phase3_overload=True, w7_model_deadline_us=[175_000, 2_000, 70_000])
        if batch:
            plan.update(phase3_batch=True, endurance=args.phase3_endurance,
                        epochs=None if args.phase3_endurance else 100,
                        seed_order="(workload + episode * 7) % 23",
                        late_policy="continue-late", schedule="isolated W7 windows" if args.phase3_w7 else "7 sequential mixed workload windows")
        freeze(args.output / "protocol.json", plan)
        try:
            commands(args, args.output / "program.log", "write_flash", "0x1000",
                     str(args.build / IMAGES[0]), "0x8000", str(args.build / IMAGES[1]),
                     "0x10000", str(args.build / IMAGES[2]))
            for reset in range(1, args.resets + 1):
                raw = args.output / f"reset-{reset}.uart"
                capture(args.port, raw, pipeline_rx, args.phase2_sweep, args.phase2_migrate,
                        batch, args.phase3_endurance, args.phase3_w7)
                freeze(raw.with_suffix(".json"), dict(reset=reset, sha256=sha(raw)))
                if batch:
                    verify_batch(raw, expected, freertos, args.phase3_endurance,
                                 args.phase3_native_handoff, args.phase3_overload, args.phase3_w7, runtime)
                else:
                    verify_run(raw, expected, smp, freertos, pipeline, pipeline_rx,
                               args.phase2_sweep, args.phase2_migrate, args.phase3_placement_holdout,
                               args.phase3_late_target)
        finally:
            # Keep the persistent backup and attempt recovery even if a run fails.
            signal.signal(signal.SIGINT, signal.SIG_IGN)
            signal.signal(signal.SIGTERM, signal.SIG_IGN)
            identify(args, args.output / "restore-identify.log")
            commands(args, args.output / "restore.log", "write_flash", "0", str(original))
            restored = Path(tmp) / "after.bin"
            commands(args, args.output / "readback.log", "read_flash", "0", str(SIZE), str(restored))
            require(sha(restored) == checksum, "ESP32 flash was not restored byte for byte")
            freeze(args.output / "restored.json", dict(flash_sha256=checksum, reset_released=True))
    replay(args.build, args.output, expected, oracle_hashes)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--build", type=Path, required=True)
    cli.add_argument("--output", type=Path, required=True)
    cli.add_argument("--port", type=Path)
    cli.add_argument("--mac")
    cli.add_argument("--lock", type=Path)
    cli.add_argument("--reuse-backup", type=Path)
    cli.add_argument("--tinyml-oracles", type=Path)
    cli.add_argument("--phase2-images", type=Path)
    cli.add_argument("--phase2-speech", type=Path)
    study = cli.add_mutually_exclusive_group()
    study.add_argument("--smp", action="store_true")
    study.add_argument("--freertos-smp", action="store_true")
    study.add_argument("--pipeline", action="store_true")
    study.add_argument("--pipeline-rx", action="store_true")
    study.add_argument("--pipeline-freertos", action="store_true")
    study.add_argument("--phase2-sweep", action="store_true")
    study.add_argument("--phase2-native", action="store_true")
    study.add_argument("--phase2-migrate", action="store_true")
    study.add_argument("--phase3-placement-holdout", action="store_true")
    study.add_argument("--phase3-late-target", action="store_true")
    study.add_argument("--phase3-batch", action="store_true")
    study.add_argument("--phase3-native", action="store_true")
    study.add_argument("--phase3-endurance", action="store_true")
    study.add_argument("--phase3-native-handoff", action="store_true")
    study.add_argument("--phase3-runtime-endurance", action="store_true")
    study.add_argument("--phase3-overload", action="store_true")
    study.add_argument("--phase3-w7", action="store_true")
    study.add_argument("--phase3-native-w7", action="store_true")
    cli.add_argument("--flash-baud", type=int, choices=(115200, 230400, 460800), default=460800)
    cli.add_argument("--resets", type=int, default=3, choices=range(1, 11))
    cli.add_argument("--replay", action="store_true")
    args = cli.parse_args()
    if not args.replay and not (args.port and args.mac and args.lock):
        cli.error("capture requires an explicitly bound --port, --mac and --lock")
    run(args)
