"""Read-only audit of the recorded MeldRT inputs and baseline evidence."""

import argparse
import hashlib
import json
from pathlib import Path
import runpy
import sys


def sha(path):
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for block in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def load(path):
    return json.loads(path.read_text())


NATIVE_CAMPAIGN = "meldrt-joint-wire-20261207-v20/record-bursts"
WIRE_STUDY = "meldrt-record-wire-20261207-v21"
RECORDED = "stm32-iot-workloads-20261202"
VISION = "meldrt-zephyr-20261204-v1"
ACOUSTIC = "meldrt-workload-matrix-20261205-tflm-stm32"
DIAGNOSIS = "meldrt-scheduling-diagnosis-20261207-v1"


def freeze(root, output, revision):
    entries = {}

    def record(relative):
        path = root / relative
        before = path.stat()
        digest = sha(path)
        after = path.stat()
        if (before.st_size, before.st_mtime_ns, before.st_ino) != (
            after.st_size, after.st_mtime_ns, after.st_ino
        ):
            raise ValueError(f"Historical input changed while hashing {relative}")
        entries[str(relative)] = dict(bytes=after.st_size, sha256=digest)
        return digest

    for board, tag in (("stm32", "v1"), ("esp32", "v2")):
        build = f"timed-nnom-{board}/build"
        for name in (f"{board}-{tag}-runs.tar.gz", f"matrix/{board}/matrix.json",
                     f"matrix/{board}/mixed_inputs.h"):
            record(f"{NATIVE_CAMPAIGN}/{build}/{name}")
        for name in (f"{board}-v2-runs.tar.gz", f"matrix/{board}/matrix.json",
                     f"matrix/{board}/mixed_inputs.h"):
            record(f"{WIRE_STUDY}/{build}/{name}")
    fixed = (
        f"{WIRE_STUDY}/SOURCE_SHA256SUMS", f"{WIRE_STUDY}/replay.py",
        f"{WIRE_STUDY}/protocol.md", f"{WIRE_STUDY}/mpu/build/stm32-mpu-runs.tar.gz",
        f"{DIAGNOSIS}/replay.py", f"{DIAGNOSIS}/replay.txt",
        f"{VISION}/build/mixed/oracle.txt",
        "meldrt-v0p1-stm32f407/build/vision/vision-gen/mnist_images.h",
        "meldrt-v0p1-stm32f407/build/vision/vision-gen/mnist_weights.h",
        f"{RECORDED}/build/f4-recorded-v1/recorded-inputs.bin",
        f"{RECORDED}/build/f4-recorded-v1/recorded-inputs.json",
        f"{RECORDED}/build/f4-recorded-v1/SHA256SUMS",
        f"{RECORDED}/runs/f4-cross-v1/protocol.json",
        f"{RECORDED}/runs/f4-cross-v1/stage-protocol.json",
        f"{RECORDED}/f4-cross-results/summary.json",
        f"{RECORDED}/f4-cross-results-rtthread/summary.json",
        f"{RECORDED}/build/f4-cross-v1/tflm-runtime/model-bindings.json",
        f"{RECORDED}/build/f4-cross-v1/tflm-runtime/har.tflite",
        f"{RECORDED}/build/f4-cross-v1/tflm-runtime/asc.tflite",
        f"{RECORDED}/build/f4-cross-v1/tflm-runtime/tflm.a",
        f"{RECORDED}/build/f4-models-v2/har_ign.o",
        f"{RECORDED}/build/f4-models-v2/har_ign_data.o",
        f"{RECORDED}/build/f4-models-v2/asc.o", f"{RECORDED}/build/f4-models-v2/asc_data.o",
        f"{ACOUSTIC}/build/matrix/stm32/matrix.json", f"{ACOUSTIC}/build/matrix/stm32/oracle.txt",
        f"{ACOUSTIC}/build/matrix/stm32/acoustic_inputs.h", f"{ACOUSTIC}/build/stm32-runs.tar.gz",
    )
    for relative in fixed:
        record(relative)
    input_root = f"{RECORDED}/build/f4-recorded-v1"
    declared_input = load(root / input_root / "recorded-inputs.json")["input_sha256"]
    if declared_input != entries[f"{input_root}/recorded-inputs.bin"]["sha256"]:
        raise ValueError("Archived sensor tensor hash differs")

    cases = {}
    for cohort in (
        "f4-cross-v1/freertos-tflm", "f4-cross-v1/rtthread-tflm",
        "f4-cross-v1/rtthread-st", "f4-cross-v1/threadx-tflm", "f4-cross-v1/threadx-st",
        "f4-zephyr-tflm-v1",
    ):
        path = root / RECORDED / "runs" / cohort
        captures = []
        for receipt in sorted(path.glob("r*/verified.json")):
            row = load(receipt)
            source = (receipt.parent / row["capture"]).resolve()
            relative = source.relative_to(root)
            if record(relative) != row["capture_sha256"]:
                raise ValueError(f"Historical hardware capture hash differs {receipt}")
            record(receipt.relative_to(root))
            captures.append(row)
        cases[cohort] = dict(
            captures=len(captures),
            firmware_sha256=sorted({r["firmware_sha256"] for r in captures}),
            resets=sorted({int(p.parent.name.split("-")[0][1:]) for p in path.glob("r*/verified.json")}),
        )
        for receipt in sorted(path.glob("connection-*/restored.json")):
            record(receipt.relative_to(root))
        if not captures:
            raise ValueError(f"Missing registered captures for {cohort}")

    # Call the archived replay functions directly. Their script entry point
    # also writes a JSON summary into the old archive.
    replay = runpy.run_path(str(root / WIRE_STUDY / "replay.py"))
    native = [row for board in ("stm32", "esp32") for row in replay["compare"](board, "v2")]
    if len(native) != 4 or any(row["windows"] != 12 for row in native):
        raise ValueError("Frozen record-wire protocol coverage differs")
    receipt = dict(meldrt_revision=revision, artifacts=entries, recorded_sensor_runs=cases,
                   record_wire_replay=native)
    if output.exists():
        if load(output) != receipt:
            raise ValueError("Baseline freeze differs from the existing receipt")
    else:
        output.parent.mkdir(parents=True, exist_ok=True)
        with output.open("x") as file:
            json.dump(receipt, file, indent=2, sort_keys=True)
            file.write("\n")
    print(json.dumps(dict(files=len(entries), sensor_runs={k: v["captures"] for k, v in cases.items()},
                          matched_profiles=len(native), windows_per_arm=12), sort_keys=True))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--reports", type=Path, required=True)
    cli.add_argument("--output", type=Path, required=True)
    cli.add_argument("--meldrt-revision", required=True)
    args = cli.parse_args()
    sys.dont_write_bytecode = True
    freeze(args.reports.resolve(), args.output.resolve(), args.meldrt_revision)
