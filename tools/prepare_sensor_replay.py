"""Bind Hepha's SRAM sensor replay to the archived TFLM engine and tensors."""

import argparse
import json
from pathlib import Path
import shutil
import subprocess

from stm32f4 import freeze, read, require, sha


ABI = ("-mcpu=cortex-m4", "-mthumb", "-mfpu=fpv4-sp-d16", "-mfloat-abi=hard")
KINDS = {"har": 1, "asc": 2}
BYTES = {"har": 288, "asc": 960}


def fnv(data):
    value = 2166136261
    for byte in data:
        value = ((value ^ byte) * 16777619) & 0xffffffff
    return value


def arm_libraries(cc, names):
    libraries = []
    for name in names:
        library = Path(subprocess.check_output(
            [str(cc), *ABI, f"-print-file-name={name}"],
            universal_newlines=True).strip()).resolve()
        require(library.is_file(), f"Missing ARM library {name}")
        libraries.append(library)
    return libraries


def finish_link(output, assets, sources):
    (output / "link-inputs.txt").write_text("".join(str(p.resolve()) + "\n" for p in sources))
    freeze(output / "assets.json", dict(assets, arm_abi=ABI, linked=[
        dict(name=p.name, sha256=sha(p), bytes=p.stat().st_size) for p in sources]))


def prepare(base, arm_bin, frozen, output, stages, engine):
    output.mkdir(parents=True, exist_ok=False)
    inputs = base / "build/f4-recorded-v1"
    runtime = base / "build/f4-cross-v1/tflm-runtime"
    sources = [inputs / name for name in ("recorded-inputs.bin", "recorded-inputs.json")]
    if engine == "tflm":
        sources += [runtime / name for name in ("har.tflite", "asc.tflite", "tflm.a")]
    binding = {}
    for path in sources:
        key = str(path.relative_to(base.parent))
        expected = frozen["artifacts"].get(key)
        actual = dict(bytes=path.stat().st_size, sha256=sha(path))
        require(expected == actual, f"{key} differs from the reuse audit")
        binding[key] = actual
    tensors = (inputs / "recorded-inputs.bin").read_bytes()
    plan = read(inputs / "recorded-inputs.json")
    require(plan["input_sha256"] == sha(inputs / "recorded-inputs.bin"), "Tensor archive mismatch")
    require(len(plan["segments"]) == 2 and plan["history_us"]["har"] < plan["history_us"]["asc"],
            "Original model order differs")
    lines = ["const SEGMENTS: [&[Release]; 2] = ["]
    for segment in plan["segments"]:
        require(segment["horizon_us"] == 2_000_000, "Unexpected replay duration")
        lines.append("    &[")
        for job in segment["jobs"]:
            kind = job["model"]
            offset = job["offset"]
            require(fnv(tensors[offset:offset + BYTES[kind]]) == job["fnv"], "Tensor checksum differs")
            lines.append("        Release { " + ", ".join(f"{key}: {value}" for key, value in (
                ("due", job["due_us"]), ("kind", KINDS[kind]), ("source", job["source_id"]),
                ("offset", offset), ("hash", job["fnv"]))) + " },")
        lines.append("    ],")
    lines += ["];",
              f"const FOCUS: [u32; 2] = {[s['focus_us'] for s in plan['segments']]};",
              f"const ASC_SCALE: f32 = {plan['asc_input_scale']};",
              f"const ASC_ZERO: i32 = {plan['asc_input_zero_point']};"]
    (output / "releases.rs").write_text("\n".join(lines) + "\n")
    for path in sources:
        shutil.copyfile(path, output / path.name)
    cc = arm_bin / "arm-none-eabi-gcc"
    if engine == "x-cube-ai":
        require(not stages, "The archived X-CUBE-AI corpus uses the shared-worker control here")
        source_dir = base / "build/f4-cross-v1/rtthread-st"
        pack = base / "vendor/pack-verified"
        objects = [source_dir / "obj" / name for name in (
            "model_replay.o", "har_ign.o", "har_ign_data.o", "asc.o", "asc_data.o")]
        historical = source_dir / "source-sha256.txt"
        require(historical.exists() and (source_dir / "workload.elf").exists(),
                "Missing archived X-CUBE-AI build")
        for obj in objects:
            shutil.copyfile(obj, output / obj.name)
        runtime_lib = pack / "Middlewares/ST/STM32_AI_Library/lib/NetworkRuntime410_CM4_GCC.a"
        cmsis = pack / "Drivers/CMSIS/Lib/GCC/libarm_cortexM4lf_math.a"
        libs = arm_libraries(cc, ("libm.a", "libc_nano.a", "libgcc.a", "libnosys.a"))
        finish_link(output, dict(original=binding, engine="X-CUBE-AI", calibration=None,
                                historical_source_sha256=sha(historical)),
                    [output / p.name for p in objects] + [runtime_lib, cmsis] + libs)
        return
    adapter = runtime / ("model_tflm_layers.o" if stages else "model_tflm.o")
    target = "threadx-tflm-layers" if stages else "freertos-tflm"
    historical_map = base / "build/f4-cross-v1" / target / "workload.map"
    require(str(adapter) in historical_map.read_text() and "replay_window" in historical_map.read_text(),
            "Adapter is absent from the archived FreeRTOS link map")
    shutil.copyfile(adapter, output / adapter.name)
    calibration = None
    if stages:
        record_root = base / "runs/f4-cross-v1"
        prior = record_root / "threadx-tflm-priors.json"
        record = read(prior)
        for name, digest in record["calibration_captures"].items():
            path = record_root / "threadx-tflm-layer-calibration" / name
            receipt = read(path / "verified.json")
            require(receipt["capture_sha256"] == digest == sha(path / receipt["capture"])
                    and receipt["firmware_sha256"] == record["firmware_sha256"],
                    "The frozen TFLM timing prior does not match the calibration readback")
        words = record["words"]
        require(len(words) == 9 and all(0 < p < 100_000 for p in words),
                "Malformed per-operator calibration")
        (output / "priors.rs").write_text(f"const PRIOR_US: [u32; 9] = {words};\n")
        calibration = dict(path=str(prior), sha256=sha(prior), words=words,
                           calibration_captures=record["calibration_captures"])

    # Embed the original model bytes with the symbol names used by model_tflm.o.
    asm = output / "model_blobs.S"
    asm.write_text(
        '.section .model_blobs,"a",%progbits\n'
        + "".join(f'.balign 16\n.global f4_{kind}_model\nf4_{kind}_model:\n.incbin "{kind}.tflite"\n'
                  for kind in KINDS))
    blobs = output / "model_blobs.o"
    subprocess.run([str(cc), *ABI, "-c", asm.name, "-o", blobs.name], cwd=output, check=True)
    libraries = arm_libraries(cc, ("libstdc++_nano.a", "libm.a", "libc_nano.a", "libgcc.a", "libnosys.a"))
    link = [output / adapter.name, blobs, output / "tflm.a", *libraries]
    finish_link(output, dict(original=binding, engine=f"archived {adapter.name} and tflm.a",
           historical_adapter_map=dict(path=str(historical_map), sha256=sha(historical_map)),
           calibration=calibration,
           model_encoding="HAR FP32, ASC INT8"), link)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--baseline", type=Path, required=True)
    cli.add_argument("--freeze", type=Path, required=True)
    cli.add_argument("--arm-bin", type=Path, required=True)
    cli.add_argument("--output", type=Path, required=True)
    cli.add_argument("--stages", action="store_true")
    cli.add_argument("--engine", choices=("tflm", "x-cube-ai"), default="tflm")
    args = cli.parse_args()
    prepare(args.baseline, args.arm_bin.resolve(), read(args.freeze), args.output.resolve(),
            args.stages, args.engine)
