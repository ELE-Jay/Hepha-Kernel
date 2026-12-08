"""Build the in-tree Hepha Kernel and the STM32F407 workload."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess


HERE = Path(__file__).resolve().parent
TARGET = "thumbv7em-none-eabihf"


def build(args):
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    arm_bin = args.arm_bin.resolve()
    target = Path(os.environ.get("CARGO_TARGET_DIR", output / "target")).resolve()
    env = dict(os.environ,
               CARGO_TARGET_DIR=str(target), CARGO_PROFILE_RELEASE_DEBUG="0")
    env.pop("HEPHA_GUEST_DIR", None)
    env.pop("HEPHA_TINYML_DIR", None)
    env.pop("HEPHA_SENSOR_REPLAY_DIR", None)
    env.pop("HEPHA_VISION_REPLAY_DIR", None)
    env.pop("HEPHA_PHASE2_EXIT_DIR", None)
    if args.guest_dir:
        env["HEPHA_GUEST_DIR"] = str(args.guest_dir.resolve())
    binary = "hepha-f407"
    feature = []
    if args.tinyml_dir:
        env["HEPHA_TINYML_DIR"] = str(args.tinyml_dir.resolve())
        binary = "hepha-tinyml-f407"
        feature = ["--features", "tinyml-replay"]
    if args.mpu_checks:
        binary = "hepha-mpu-f407"
        feature = ["--features", "mpu-checks"]
    if args.mpu_cost:
        binary = "hepha-mpu-cost-f407"
    if args.coordination:
        binary = "hepha-schedule-f407"
        feature = ["--features", "coordination"]
    if args.phase2_exit_dir:
        env["HEPHA_PHASE2_EXIT_DIR"] = str(args.phase2_exit_dir.resolve())
        binary = "hepha-phase2-f407"
        features = "phase2-exit"
        if args.phase2_resume:
            binary, features = "hepha-resume-f407", "phase2-resume"
        if args.phase2_unified:
            binary, features = "hepha-unified-f407", "phase2-unified"
        if args.phase2_resources:
            binary, features = "hepha-unified-f407", "phase2-resources"
        if args.phase3_protected:
            binary, features = "hepha-unified-f407", "phase3-protected"
        if args.phase3_ipc_timing:
            binary, features = "hepha-unified-f407", "phase3-ipc-timing"
        if args.phase3_fine:
            binary, features = "hepha-unified-f407", "phase3-fine"
        if args.phase3_formal:
            binary, features = "hepha-unified-f407", "phase3-formal"
        if args.phase3_sustain:
            binary, features = "hepha-unified-f407", "phase3-sustain"
        feature = ["--features", features]
    if args.sensor_replay_dir:
        env["HEPHA_SENSOR_REPLAY_DIR"] = str(args.sensor_replay_dir.resolve())
        env["CARGO_PROFILE_RELEASE_OPT_LEVEL"] = "s"
        binary = "hepha-sensors-f407"
        stages = (args.sensor_replay_dir / "priors.rs").is_file()
        if args.sensor_flash and stages:
            raise ValueError("The stage control requires the matched SRAM layout")
        sensor = "sensor-stages" if stages else "sensor-flash" if args.sensor_flash else "sensor-replay"
        feature = ["--features", sensor]
    if args.vision_replay_dir:
        env["HEPHA_VISION_REPLAY_DIR"] = str(args.vision_replay_dir.resolve())
        env["CARGO_PROFILE_RELEASE_OPT_LEVEL"] = "s"
        binary = "hepha-vision-f407"
        feature = ["--features", "vision-replay" if args.vision_flash else "vision-sram"]
    mode = ["--offline"] if args.offline else []
    subprocess.run(["cargo", "build", "--bin", binary, "--locked", "--release",
                    "--target", TARGET, "--jobs", "2", *feature, *mode],
                   cwd=HERE, env=env, check=True)

    elf = output / "workload.elf"
    shutil.copyfile(target / TARGET / "release" / binary, elf)
    subprocess.run([str(arm_bin / "arm-none-eabi-objcopy"), "-O", "binary",
                    str(elf), str(output / "workload.bin")], check=True)
    with (output / "symbols.txt").open("w") as symbols:
        subprocess.run([str(arm_bin / "arm-none-eabi-nm"), "-S", str(elf)],
                       stdout=symbols, check=True)
    subprocess.run([str(arm_bin / "arm-none-eabi-size"), str(elf)], check=True)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--output", type=Path, required=True)
    cli.add_argument("--arm-bin", type=Path, required=True)
    workload = cli.add_mutually_exclusive_group()
    workload.add_argument("--guest-dir", type=Path)
    workload.add_argument("--tinyml-dir", type=Path)
    workload.add_argument("--mpu-checks", action="store_true")
    workload.add_argument("--mpu-cost", action="store_true")
    workload.add_argument("--coordination", action="store_true")
    workload.add_argument("--phase2-exit-dir", type=Path)
    phase2 = cli.add_mutually_exclusive_group()
    phase2.add_argument("--phase2-resume", action="store_true")
    phase2.add_argument("--phase2-unified", action="store_true")
    phase2.add_argument("--phase2-resources", action="store_true")
    phase2.add_argument("--phase3-protected", action="store_true")
    phase2.add_argument("--phase3-ipc-timing", action="store_true")
    phase2.add_argument("--phase3-fine", action="store_true")
    phase2.add_argument("--phase3-formal", action="store_true")
    phase2.add_argument("--phase3-sustain", action="store_true")
    workload.add_argument("--sensor-replay-dir", type=Path)
    workload.add_argument("--vision-replay-dir", type=Path)
    cli.add_argument("--sensor-flash", action="store_true")
    cli.add_argument("--vision-flash", action="store_true")
    cli.add_argument("--offline", action="store_true")
    args = cli.parse_args()
    if args.sensor_flash and not args.sensor_replay_dir:
        cli.error("--sensor-flash requires --sensor-replay-dir")
    if args.vision_flash and not args.vision_replay_dir:
        cli.error("--vision-flash requires --vision-replay-dir")
    if (args.phase2_resume or args.phase2_unified or args.phase2_resources
            or args.phase3_protected or args.phase3_ipc_timing or args.phase3_fine or args.phase3_formal
            or args.phase3_sustain) and not args.phase2_exit_dir:
        cli.error("Phase II variants require --phase2-exit-dir")
    build(args)
