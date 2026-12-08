"""Capture or replay Hepha's single-PRO-CPU ESP32 firmware."""

import argparse
import fcntl
import gzip
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

from capture import classify, refine
from stm32f4 import freeze, read, require, sha
from tinyml_capture import oracle

SIZE = 4 * 1024 * 1024
CYCLES_PER_US = 240
SEEDS = 8
RUNS = 4 * SEEDS
IMAGES = ("bootloader.bin", "partitions.bin", "application.bin", "hepha-esp32.elf")
PREFIX = b"HEPHA ESP32 "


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


def capture(port, output):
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
        deadline = time.monotonic() + 18
        end = b""
        with output.open("xb") as file:
            while time.monotonic() < deadline:
                block = device.read(1024)
                file.write(block)
                end = (end + block)[-2048:]
                if PREFIX + b"DONE " in end or PREFIX + b"FAIL" in end:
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


def replay(build, output, expected, oracle_hashes):
    plan = read(output / "protocol.json")
    for name in IMAGES:
        require(sha(build / name) == plan["images"][name], f"Firmware hash differs: {name}")
    proof = read(output / "restored.json")
    require(proof["flash_sha256"] == plan["original_sha256"], "ESP32 recovery proof differs")
    require(plan.get("oracle_sha256") == oracle_hashes, "ESP32 model oracle binding differs")
    rows = []
    for reset in range(1, plan["resets"] + 1):
        raw = output / f"reset-{reset}.uart"
        require(sha(raw) == read(raw.with_suffix(".json"))["sha256"], "ESP32 serial capture hash differs")
        verified = verify_tinyml(raw, expected) if expected else verify_uart(raw)
        rows.extend(dict(row, reset=reset) for row in verified)
    result = dict(resets=plan["resets"], core="PRO", cpu_hz=240_000_000)
    if expected:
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
    expected, oracle_hashes = oracle(args.tinyml_oracles) if args.tinyml_oracles else (None, None)
    if args.replay:
        replay(args.build, args.output, expected, oracle_hashes)
        return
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
        freeze(args.output / "protocol.json", plan)
        try:
            commands(args, args.output / "program.log", "write_flash", "0x1000",
                     str(args.build / IMAGES[0]), "0x8000", str(args.build / IMAGES[1]),
                     "0x10000", str(args.build / IMAGES[2]))
            for reset in range(1, args.resets + 1):
                raw = args.output / f"reset-{reset}.uart"
                capture(args.port, raw)
                freeze(raw.with_suffix(".json"), dict(reset=reset, sha256=sha(raw)))
                if expected:
                    verify_tinyml(raw, expected)
                else:
                    verify_uart(raw)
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
    cli.add_argument("--flash-baud", type=int, choices=(115200, 230400, 460800), default=460800)
    cli.add_argument("--resets", type=int, default=3, choices=range(1, 4))
    cli.add_argument("--replay", action="store_true")
    args = cli.parse_args()
    if not args.replay and not (args.port and args.mac and args.lock):
        cli.error("capture requires an explicitly bound --port, --mac and --lock")
    run(args)
